(function () {
  "use strict";

  const view = document.getElementById("view");
  const tabs = document.getElementById("tabs");
  let activeTab = "dashboard";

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
    if (opts.body !== undefined) {
      opts.method = opts.method || "POST";
      opts.headers = Object.assign({ "Content-Type": "application/json" }, opts.headers || {});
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

  let providersCache = [];
  let modelsCache = [];
  let deploymentsCache = [];
  let profilesCache = [];
  let registryAgentsCache = [];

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

  // -- Tabs -----------------------------------------------------------------
  async function showDashboard() {
    loading("dashboard");
    try {
      const results = await Promise.all([
        api("/api/v1/summary"),
        api("/api/v1/sync/history")
      ]);
      const s = results[0];
      const history = results[1];
      const stats = [
        ["Providers", s.providers],
        ["Models", s.models],
        ["Deployments", s.deployments],
        ["Profiles", s.profiles],
        ["Agents", s.agents]
      ];
      let html = pageHeader("Dashboard", "Registry overview and recent write activity") + '<div class="cards">';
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
      setHtml(html);
    } catch (err) {
      showError(err);
    }
  }

  function openProviderModal(existing) {
    const isEdit = !!existing;
    const p = existing || {};
    const auth = p.authentication || { type: "none" };
    const authType = auth.type || "none";
    const optsValue = p.options && typeof p.options === "object" && !Array.isArray(p.options) && Object.keys(p.options).length
      ? JSON.stringify(p.options, null, 2)
      : "";
    const html =
      '<div class="form-grid">' +
      field("id", "ID", textInput("id", p.id || "", { placeholder: "openrouter", disabled: isEdit, autocomplete: true }), {
        help: isEdit ? "ID cannot be changed." : "Unique id, no whitespace or '/'."
      }) +
      field("name", "Name", textInput("name", p.name || "", { placeholder: "OpenRouter" })) +
      field("kind", "Kind", selectInput("kind", ["hosted", "network", "local"], p.kind || "hosted")) +
      field("protocol", "Protocol", selectInput("protocol", ALL_PROTOCOLS, p.protocol || "openai-chat-completions")) +
      field("base_url", "Base URL", textInput("base_url", p.base_url || "", { placeholder: "https://openrouter.ai/api/v1" }), { wide: true }) +
      field("auth_type", "Authentication", selectInput("auth_type", ["none", "bearer", "basic", "other"], authType)) +
      field("secret_ref", "Secret reference", textInput("secret_ref", auth.secret_ref || "", {
        placeholder: "environment:OPENCODE_API_KEY", autocomplete: true
      }), {
        wide: true,
        wrapperId: "provider-secret-ref-field",
        help: "Secret reference only — raw API keys are rejected. Use environment:VAR_NAME, keychain:umr/name or external_helper:name."
      }) +
      '</div>' +
      '<p class="field-help" id="provider-auth-other-note" hidden>Opaque "other" auth is stored without echoing its payload.</p>' +
      '<div class="form-grid">' +
      '<div class="field field-wide">' + checkboxField("enabled", "Enabled", p.enabled === undefined ? true : !!p.enabled) + "</div>" +
      field("options", "Options (JSON, optional)", textareaInput("options", optsValue, {
        placeholder: '{"header_timeout": 30}', rows: 2
      }), { wide: true }) +
      "</div>";

    openModal({
      title: isEdit ? "Edit provider" : "Add provider",
      html: html,
      submitLabel: isEdit ? "Save changes" : "Create provider",
      onSave: async function (form) {
        const v = readForm(form);
        const id = isEdit ? p.id : requireValue(v.id, "ID");
        const name = requireValue(v.name, "Name");
        const baseUrl = requireValue(v.base_url, "Base URL");
        let authentication;
        if (v.auth_type === "none") {
          authentication = { type: "none" };
        } else if (v.auth_type === "other") {
          authentication = { type: "other" };
        } else {
          const ref = requireValue(v.secret_ref, "Secret reference");
          if (ref.indexOf(":") < 0) {
            throw new Error("Secret reference must look like environment:VAR_NAME or keychain:umr/name.");
          }
          authentication = { type: v.auth_type, secret_ref: ref };
        }
        const body = {
          confirm: true,
          name: name,
          kind: v.kind,
          protocol: v.protocol,
          base_url: baseUrl,
          authentication: authentication,
          enabled: !!v.enabled
        };
        if (v.options) body.options = parseJsonInput(v.options, "Options");
        else if (isEdit) body.options = null;
        if (isEdit) {
          await api("/api/v1/providers/" + encodeURIComponent(id), { method: "PUT", body: body });
          setNotice("ok", "Provider <code>" + esc(id) + "</code> updated.");
        } else {
          body.id = id;
          await api("/api/v1/providers", { body: body });
          setNotice("ok", "Provider <code>" + esc(id) + "</code> created.");
        }
        await showProviders();
      }
    });

    // Wire dynamic auth fields after the modal is in the DOM.
    const dialogForm = document.querySelector(".modal-form");
    if (dialogForm) {
      const syncAuth = function () {
        const t = dialogForm.elements.auth_type.value;
        const refField = dialogForm.querySelector("#provider-secret-ref-field");
        if (refField) refField.hidden = !(t === "bearer" || t === "basic");
        const otherNote = dialogForm.querySelector("#provider-auth-other-note");
        if (otherNote) otherNote.hidden = t !== "other";
      };
      dialogForm.elements.auth_type.addEventListener("change", syncAuth);
      syncAuth();
    }
  }

  async function deleteProvider(id) {
    if (!window.confirm(
      'Delete provider "' + id + '"?\n\nA registry backup will be created first. Deployments referencing this provider will block deletion.'
    )) return;
    try {
      const res = await api("/api/v1/providers/" + encodeURIComponent(id), {
        method: "DELETE", body: { confirm: true }
      });
      setNotice("ok", "Provider <code>" + esc(id) + "</code> deleted." +
        (res && res.backup ? " Backup: <code>" + esc(res.backup) + "</code>" : ""));
    } catch (err) {
      setNotice("err", "<strong>Could not delete provider:</strong> " + errHtml(err));
    }
    await showProviders();
  }

  async function showProviders() {
    loading("providers");
    try {
      const data = await api("/api/v1/providers");
      providersCache = data.providers || [];
      const rows = providersCache.map(function (p) {
        const auth = p.authentication || {};
        const cred =
          auth.type === "none"
            ? badge("none", "muted")
            : badge(auth.type || "unknown", "info") +
              (auth.secret_ref ? ' <code>' + esc(auth.secret_ref) + "</code>" : "");
        return [
          "<code>" + esc(p.id) + "</code>",
          esc(p.name),
          esc(p.kind),
          esc(p.protocol),
          "<code>" + esc(p.base_url) + "</code>",
          p.enabled ? badge("enabled", "ok") : badge("disabled", "warn"),
          cred,
          rowActions([
            { label: "Edit", attrs: 'data-edit-provider="' + esc(p.id) + '"' },
            { label: "Delete", attrs: 'data-del-provider="' + esc(p.id) + '"', danger: true }
          ])
        ];
      });
      setHtml(
        pageHeader(
          "Providers",
          "Credentials are references only; raw secret values never leave the registry.",
          '<button id="add-provider-btn" class="btn btn-primary btn-sm">Add provider</button>'
        ) +
          '<div class="card">' +
          table(["ID", "Name", "Kind", "Protocol", "Base URL", "State", "Credential ref", ""], rows) +
          "</div>"
      );
      const addBtn = document.getElementById("add-provider-btn");
      if (addBtn) addBtn.addEventListener("click", function () { openProviderModal(null); });
      view.querySelectorAll("[data-edit-provider]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          const p = findById(providersCache, btn.getAttribute("data-edit-provider"));
          if (p) openProviderModal(p);
        });
      });
      view.querySelectorAll("[data-del-provider]").forEach(function (btn) {
        btn.addEventListener("click", function () { deleteProvider(btn.getAttribute("data-del-provider")); });
      });
    } catch (err) {
      showError(err);
    }
  }

  function openModelModal(existing) {
    const isEdit = !!existing;
    const m = existing || {};
    const modalities = Array.isArray(m.modalities) && m.modalities.length ? m.modalities.join(", ") : "text";
    const tags = Array.isArray(m.tags) ? m.tags.join(", ") : "";
    const provenance = m.provenance || "";
    const provenanceOptions = [{ value: "", label: "(none)" }].concat(PROVENANCE_VALUES.map(function (v) {
      return { value: v, label: v };
    }));
    const html =
      '<div class="form-grid">' +
      field("id", "ID", textInput("id", m.id || "", { placeholder: "glm-5.3-flash", disabled: isEdit, autocomplete: true }), {
        help: isEdit ? "ID cannot be changed." : "Unique id, no whitespace or '/'."
      }) +
      field("name", "Name", textInput("name", m.name || "", { placeholder: "GLM 5.3 Flash" })) +
      field("modalities", "Modalities (comma-separated)", textInput("modalities", modalities, { placeholder: "text, image" }), {
        help: "text, image, audio or video. Defaults to text."
      }) +
      field("tags", "Tags (comma-separated)", textInput("tags", tags, { placeholder: "coding, fast" })) +
      field("publisher", "Publisher", textInput("publisher", m.publisher || "", { placeholder: "Z.AI" })) +
      field("provenance", "Provenance", selectInput("provenance", provenanceOptions, provenance)) +
      field("description", "Description", textareaInput("description", m.description || "", { rows: 2 }), { wide: true }) +
      field("local_path", "Local path", textInput("local_path", m.local_path || "", { placeholder: "/models/model.gguf" })) +
      field("quantisation", "Quantisation", textInput("quantisation", m.quantisation || "", { placeholder: "Q4_K_M" })) +
      field("tokenizer", "Tokenizer", textInput("tokenizer", m.tokenizer || "", { placeholder: "qwen2" })) +
      field("architecture", "Architecture", textInput("architecture", m.architecture || "", { placeholder: "transformer" })) +
      "</div>";

    openModal({
      title: isEdit ? "Edit model" : "Add model",
      html: html,
      submitLabel: isEdit ? "Save changes" : "Create model",
      onSave: async function (form) {
        const v = readForm(form);
        const id = isEdit ? m.id : requireValue(v.id, "ID");
        const name = requireValue(v.name, "Name");
        const mods = parseList(v.modalities);
        if (!mods.length) mods.push("text");
        const body = {
          confirm: true,
          name: name,
          modalities: mods,
          tags: parseList(v.tags),
          publisher: v.publisher || null,
          description: v.description || null,
          local_path: v.local_path || null,
          quantisation: v.quantisation || null,
          tokenizer: v.tokenizer || null,
          architecture: v.architecture || null,
          provenance: v.provenance || null
        };
        if (isEdit) {
          await api("/api/v1/models/" + encodeURIComponent(id), { method: "PUT", body: body });
          setNotice("ok", "Model <code>" + esc(id) + "</code> updated.");
        } else {
          body.id = id;
          await api("/api/v1/models", { body: body });
          setNotice("ok", "Model <code>" + esc(id) + "</code> created.");
        }
        await showModels();
      }
    });
  }

  async function deleteModel(id) {
    if (!window.confirm(
      'Delete model "' + id + '"?\n\nA registry backup will be created first. Deployments referencing this model will block deletion.'
    )) return;
    try {
      const res = await api("/api/v1/models/" + encodeURIComponent(id), {
        method: "DELETE", body: { confirm: true }
      });
      setNotice("ok", "Model <code>" + esc(id) + "</code> deleted." +
        (res && res.backup ? " Backup: <code>" + esc(res.backup) + "</code>" : ""));
    } catch (err) {
      setNotice("err", "<strong>Could not delete model:</strong> " + errHtml(err));
    }
    await showModels();
  }

  async function showModels() {
    loading("models");
    try {
      const data = await api("/api/v1/models");
      modelsCache = data.models || [];
      const rows = modelsCache.map(function (m) {
        return [
          "<code>" + esc(m.id) + "</code>",
          esc(m.name),
          esc(m.publisher || "—"),
          (m.tags || []).map(function (t) { return badge(t, "muted"); }).join(" ") || "—",
          esc(m.provenance || "—"),
          rowActions([
            { label: "Edit", attrs: 'data-edit-model="' + esc(m.id) + '"' },
            { label: "Delete", attrs: 'data-del-model="' + esc(m.id) + '"', danger: true }
          ])
        ];
      });
      setHtml(pageHeader(
        "Models",
        "Models registered in the local registry",
        '<button id="add-model-btn" class="btn btn-primary btn-sm">Add model</button>'
      ) + '<div class="card">' +
        table(["ID", "Name", "Publisher", "Tags", "Provenance", ""], rows) + "</div>");
      const addBtn = document.getElementById("add-model-btn");
      if (addBtn) addBtn.addEventListener("click", function () { openModelModal(null); });
      view.querySelectorAll("[data-edit-model]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          const m = findById(modelsCache, btn.getAttribute("data-edit-model"));
          if (m) openModelModal(m);
        });
      });
      view.querySelectorAll("[data-del-model]").forEach(function (btn) {
        btn.addEventListener("click", function () { deleteModel(btn.getAttribute("data-del-model")); });
      });
    } catch (err) {
      showError(err);
    }
  }

  async function openDeploymentModal(existing) {
    const isEdit = !!existing;
    const d = existing || {};
    let models, providers;
    try {
      const results = await Promise.all([api("/api/v1/models"), api("/api/v1/providers")]);
      models = results[0].models || [];
      providers = results[1].providers || [];
    } catch (err) {
      toast("Could not load models/providers: " + errHtml(err), "err");
      return;
    }
    const modelOptions = models.map(function (m) { return { value: m.id, label: m.id + " — " + m.name }; });
    const providerOptions = providers.map(function (p) { return { value: p.id, label: p.id + " — " + p.name }; });
    if (isEdit && d.model && !modelOptions.some(function (o) { return o.value === d.model; })) {
      modelOptions.push({ value: d.model, label: d.model + " (missing)" });
    }
    if (isEdit && d.provider && !providerOptions.some(function (o) { return o.value === d.provider; })) {
      providerOptions.push({ value: d.provider, label: d.provider + " (missing)" });
    }
    const limits = d.limits || {};
    const caps = d.capabilities || {};
    const pricing = d.pricing || {};
    const protocol = d.protocol || "";
    const protocolOptions = [{ value: "", label: "(inherit provider)" }].concat(ALL_PROTOCOLS.map(function (p) {
      return { value: p, label: p };
    }));
    const pricingCurrency = pricing.currency || "USD";
    const optsValue = d.options && typeof d.options === "object" && !Array.isArray(d.options) && Object.keys(d.options).length
      ? JSON.stringify(d.options, null, 2)
      : "";

    let capHtml = "";
    CAP_FIELDS.forEach(function (key) {
      capHtml += field(
        "cap_" + key,
        CAP_LABELS[key],
        selectInput("cap_" + key, TRI_STATES, caps[key] || "unknown")
      );
    });

    const html =
      '<div class="form-grid">' +
      field("id", "ID", textInput("id", d.id || "", { placeholder: "glm-flash", disabled: isEdit, autocomplete: true }), {
        help: isEdit ? "ID cannot be changed." : "Unique id, no whitespace or '/'."
      }) +
      field("model", "Model", selectInput("model", modelOptions, d.model || "")) +
      field("provider", "Provider", selectInput("provider", providerOptions, d.provider || "")) +
      field("model_id", "Provider model ID", textInput("model_id", d.model_id || "", { placeholder: "z-ai/glm-5.3-flash" })) +
      field("protocol", "Protocol override", selectInput("protocol", protocolOptions, protocol)) +
      field("endpoint_override", "Endpoint override", textInput("endpoint_override", d.endpoint_override || "", { placeholder: "/v1/responses" })) +
      '<div class="field field-wide">' + checkboxField("available", "Available", d.available === undefined ? true : !!d.available) + "</div>" +
      field("context_window", "Context window", textInput("context_window", limits.context_window === undefined ? "" : limits.context_window, { type: "number", min: 0, step: 1 })) +
      field("max_output_tokens", "Max output tokens", textInput("max_output_tokens", limits.max_output_tokens === undefined ? "" : limits.max_output_tokens, { type: "number", min: 0, step: 1 })) +
      '</div>' +
      '<div class="form-section"><h4>Capabilities</h4><div class="form-grid form-grid-3">' + capHtml + "</div></div>" +
      '<div class="form-section"><h4>Pricing (per million tokens)</h4><div class="form-grid">' +
      field("price_input", "Input", textInput("price_input", pricing.input_per_million === undefined ? "" : pricing.input_per_million, { type: "number", step: "any", min: 0 })) +
      field("price_output", "Output", textInput("price_output", pricing.output_per_million === undefined ? "" : pricing.output_per_million, { type: "number", step: "any", min: 0 })) +
      field("price_cache_read", "Cache read", textInput("price_cache_read", pricing.cache_read_per_million === undefined ? "" : pricing.cache_read_per_million, { type: "number", step: "any", min: 0 })) +
      field("price_currency", "Currency", textInput("price_currency", pricingCurrency, { placeholder: "USD" })) +
      "</div></div>" +
      '<div class="form-grid">' +
      field("options", "Options (JSON, optional)", textareaInput("options", optsValue, {
        placeholder: '{"reasoning_effort": "high"}', rows: 2
      }), { wide: true }) +
      "</div>";

    openModal({
      title: isEdit ? "Edit deployment" : "Add deployment",
      html: html,
      submitLabel: isEdit ? "Save changes" : "Create deployment",
      onSave: async function (form) {
        const v = readForm(form);
        const id = isEdit ? d.id : requireValue(v.id, "ID");
        const model = requireValue(v.model, "Model");
        const provider = requireValue(v.provider, "Provider");
        const modelId = requireValue(v.model_id, "Provider model ID");
        const cw = parseOptionalInt(v.context_window, "Context window");
        const mo = parseOptionalInt(v.max_output_tokens, "Max output tokens");
        const limitsObj = {};
        if (cw !== undefined) limitsObj.context_window = cw;
        if (mo !== undefined) limitsObj.max_output_tokens = mo;
        const capabilities = {};
        CAP_FIELDS.forEach(function (key) {
          capabilities[key] = v["cap_" + key] || "unknown";
        });
        const pIn = parseOptionalNumber(v.price_input, "Input price");
        const pOut = parseOptionalNumber(v.price_output, "Output price");
        const pCache = parseOptionalNumber(v.price_cache_read, "Cache read price");
        const currency = (v.price_currency || "").trim() || "USD";
        let pricingObj = null;
        if (pIn !== undefined || pOut !== undefined || pCache !== undefined) {
          pricingObj = { currency: currency };
          if (pIn !== undefined) pricingObj.input_per_million = pIn;
          if (pOut !== undefined) pricingObj.output_per_million = pOut;
          if (pCache !== undefined) pricingObj.cache_read_per_million = pCache;
        } else if (currency.toUpperCase() !== "USD") {
          pricingObj = { currency: currency };
        }
        const body = {
          confirm: true,
          model: model,
          provider: provider,
          model_id: modelId,
          protocol: v.protocol ? v.protocol : null,
          endpoint_override: v.endpoint_override || null,
          available: !!v.available,
          limits: limitsObj,
          capabilities: capabilities,
          pricing: pricingObj
        };
        if (v.options) body.options = parseJsonInput(v.options, "Options");
        else if (isEdit) body.options = null;
        if (isEdit) {
          await api("/api/v1/deployments/" + encodeURIComponent(id), { method: "PUT", body: body });
          setNotice("ok", "Deployment <code>" + esc(id) + "</code> updated.");
        } else {
          body.id = id;
          await api("/api/v1/deployments", { body: body });
          setNotice("ok", "Deployment <code>" + esc(id) + "</code> created.");
        }
        await showDeployments();
      }
    });
  }

  async function deleteDeployment(id) {
    if (!window.confirm(
      'Delete deployment "' + id + '"?\n\nA registry backup will be created first. Profiles referencing this deployment may become invalid.'
    )) return;
    try {
      const res = await api("/api/v1/deployments/" + encodeURIComponent(id), {
        method: "DELETE", body: { confirm: true }
      });
      setNotice("ok", "Deployment <code>" + esc(id) + "</code> deleted." +
        (res && res.backup ? " Backup: <code>" + esc(res.backup) + "</code>" : ""));
    } catch (err) {
      setNotice("err", "<strong>Could not delete deployment:</strong> " + errHtml(err));
    }
    await showDeployments();
  }

  async function showDeployments() {
    loading("deployments");
    try {
      const data = await api("/api/v1/deployments");
      deploymentsCache = data.deployments || [];
      const rows = deploymentsCache.map(function (d) {
        const limits = d.limits || {};
        return [
          "<code>" + esc(d.id) + "</code>",
          "<code>" + esc(d.model) + "</code>",
          "<code>" + esc(d.provider) + "</code>",
          "<code>" + esc(d.model_id) + "</code>",
          d.available ? badge("available", "ok") : badge("unavailable", "warn"),
          esc(limits.context_window || "—") + " / " + esc(limits.max_output_tokens || "—"),
          rowActions([
            { label: "Edit", attrs: 'data-edit-deployment="' + esc(d.id) + '"' },
            { label: "Delete", attrs: 'data-del-deployment="' + esc(d.id) + '"', danger: true }
          ])
        ];
      });
      setHtml(pageHeader(
        "Deployments",
        "Concrete provider and model targets available to profiles",
        '<button id="add-deployment-btn" class="btn btn-primary btn-sm">Add deployment</button>'
      ) + '<div class="card">' +
        table(["ID", "Model", "Provider", "Model ID", "Available", "Context / Output", ""], rows) +
        "</div>");
      const addBtn = document.getElementById("add-deployment-btn");
      if (addBtn) addBtn.addEventListener("click", function () { openDeploymentModal(null); });
      view.querySelectorAll("[data-edit-deployment]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          const d = findById(deploymentsCache, btn.getAttribute("data-edit-deployment"));
          if (d) openDeploymentModal(d);
        });
      });
      view.querySelectorAll("[data-del-deployment]").forEach(function (btn) {
        btn.addEventListener("click", function () { deleteDeployment(btn.getAttribute("data-del-deployment")); });
      });
    } catch (err) {
      showError(err);
    }
  }

  async function openProfileModal(existing) {
    const isEdit = !!existing;
    const p = existing || {};
    let deployments;
    try {
      const data = await api("/api/v1/deployments");
      deployments = data.deployments || [];
    } catch (err) {
      toast("Could not load deployments: " + errHtml(err), "err");
      return;
    }
    if (!deployments.length && !isEdit) {
      toast("Create a deployment before adding a profile.", "err");
      return;
    }
    const depOptions = deployments.map(function (d) {
      return { value: d.id, label: d.id + " — " + d.model + " @ " + d.provider };
    });
    if (isEdit && p.deployment && !depOptions.some(function (o) { return o.value === p.deployment; })) {
      depOptions.push({ value: p.deployment, label: p.deployment + " (missing)" });
    }
    const html =
      '<div class="form-grid">' +
      field("id", "ID", textInput("id", p.id || "", { placeholder: "fast", disabled: isEdit, autocomplete: true }), {
        help: isEdit ? "ID cannot be changed." : "Unique id, no whitespace or '/'."
      }) +
      field("name", "Name", textInput("name", p.name || "", { placeholder: "Fast" })) +
      field("deployment", "Deployment", selectInput("deployment", depOptions, p.deployment || ""), { wide: true }) +
      field("description", "Description (optional)", textareaInput("description", p.description || "", { rows: 2 }), { wide: true }) +
      "</div>";

    openModal({
      title: isEdit ? "Edit profile" : "Add profile",
      html: html,
      submitLabel: isEdit ? "Save changes" : "Create profile",
      onSave: async function (form) {
        const v = readForm(form);
        const id = isEdit ? p.id : requireValue(v.id, "ID");
        const name = requireValue(v.name, "Name");
        const deployment = requireValue(v.deployment, "Deployment");
        const body = {
          confirm: true,
          name: name,
          deployment: deployment,
          description: v.description ? v.description : null
        };
        if (isEdit) {
          await api("/api/v1/profiles/" + encodeURIComponent(id), { method: "PUT", body: body });
          setNotice("ok", "Profile <code>" + esc(id) + "</code> updated.");
        } else {
          body.id = id;
          await api("/api/v1/profiles", { body: body });
          setNotice("ok", "Profile <code>" + esc(id) + "</code> created.");
        }
        await showProfiles();
      }
    });
  }

  async function deleteProfile(id) {
    if (!window.confirm(
      'Delete profile "' + id + '"?\n\nA registry backup will be created first. Agents referencing this profile will block deletion.'
    )) return;
    try {
      const res = await api("/api/v1/profiles/" + encodeURIComponent(id), {
        method: "DELETE", body: { confirm: true }
      });
      if (res && res.default_profile_cleared) {
        setNotice("warn", "Profile <code>" + esc(id) +
          "</code> deleted. It was the default profile, so the default profile setting was cleared." +
          (res.backup ? " Backup: <code>" + esc(res.backup) + "</code>" : ""));
      } else {
        setNotice("ok", "Profile <code>" + esc(id) + "</code> deleted." +
          (res && res.backup ? " Backup: <code>" + esc(res.backup) + "</code>" : ""));
      }
    } catch (err) {
      setNotice("err", "<strong>Could not delete profile:</strong> " + errHtml(err));
    }
    await showProfiles();
  }

  async function showProfiles() {
    loading("profiles");
    try {
      const data = await api("/api/v1/profiles");
      profilesCache = data.profiles || [];
      const rows = profilesCache.map(function (p) {
        const isDefault = data.default_profile === p.id;
        return [
          "<code>" + esc(p.id) + "</code>",
          esc(p.name),
          "<code>" + esc(p.deployment) + "</code>",
          (p.fallbacks || []).map(function (f) { return "<code>" + esc(f) + "</code>"; }).join(" ") || "—",
          isDefault ? badge("default", "ok") : "",
          rowActions([
            { label: "Use as default", attrs: 'data-use-profile="' + esc(p.id) + '"', disabled: isDefault },
            { label: "Edit", attrs: 'data-edit-profile="' + esc(p.id) + '"' },
            { label: "Delete", attrs: 'data-del-profile="' + esc(p.id) + '"', danger: true }
          ])
        ];
      });
      let html = pageHeader(
        "Profiles",
        "Default profile and fallback chains",
        '<button id="add-profile-btn" class="btn btn-primary btn-sm">Add profile</button>'
      );
      html += '<div class="card">' + table(["ID", "Name", "Deployment", "Fallbacks", "Default", ""], rows) + "</div>";
      setHtml(html);

      const addBtn = document.getElementById("add-profile-btn");
      if (addBtn) addBtn.addEventListener("click", function () { openProfileModal(null); });
      view.querySelectorAll("[data-edit-profile]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          const p = findById(profilesCache, btn.getAttribute("data-edit-profile"));
          if (p) openProfileModal(p);
        });
      });
      view.querySelectorAll("[data-del-profile]").forEach(function (btn) {
        btn.addEventListener("click", function () { deleteProfile(btn.getAttribute("data-del-profile")); });
      });
      view.querySelectorAll("[data-use-profile]").forEach(function (btn) {
        btn.addEventListener("click", async function () {
          const id = btn.getAttribute("data-use-profile");
          if (!window.confirm('Set default profile to "' + id + '"?')) return;
          btn.disabled = true;
          try {
            await api("/api/v1/profiles/use", { body: { id: id, confirm: true } });
            setNotice("ok", "Default profile set to <code>" + esc(id) + "</code>.");
            await showProfiles();
          } catch (err) {
            setNotice("err", "<strong>Could not set default profile:</strong> " + errHtml(err));
            await showProfiles();
          }
        });
      });
    } catch (err) {
      showError(err);
    }
  }

  let inspectResult = null;

  function agentKindLabel(a) {
    const kind = a.kind || (AGENT_KINDS.indexOf(a.id) >= 0 ? a.id : "");
    if (!kind) return "custom";
    return AGENT_KIND_LABELS[kind] || kind;
  }

  async function openAgentModal(existing) {
    const isEdit = !!existing;
    const a = existing || {};
    let profiles;
    try {
      const data = await api("/api/v1/profiles");
      profiles = data.profiles || [];
    } catch (err) {
      toast("Could not load profiles: " + errHtml(err), "err");
      return;
    }
    const profileOptions = [{ value: "", label: "(none)" }].concat(profiles.map(function (p) {
      return { value: p.id, label: p.id + " — " + p.name };
    }));
    if (isEdit && a.profile && !profileOptions.some(function (o) { return o.value === a.profile; })) {
      profileOptions.push({ value: a.profile, label: a.profile + " (missing)" });
    }
    const kindOptions = AGENT_KINDS.map(function (k) {
      return { value: k, label: AGENT_KIND_LABELS[k] + " (" + k + ")" };
    });
    const defaultKind = a.kind || (AGENT_KINDS.indexOf(a.id) >= 0 ? a.id : "opencode");
    const html =
      '<div class="form-grid">' +
      field("id", "ID", textInput("id", a.id || "", { placeholder: "opencode", disabled: isEdit, autocomplete: true }), {
        help: isEdit ? "ID cannot be changed." : "Unique id, no whitespace or '/'."
      }) +
      field("kind", "Kind", selectInput("kind", kindOptions, defaultKind), {
        help: "Agent kind; the registry key (ID) identifies the agent."
      }) +
      '<div class="field field-wide">' + checkboxField("enabled", "Enabled (allow UMR sync)", a.enabled === undefined ? false : !!a.enabled) + "</div>" +
      field("profile", "Profile", selectInput("profile", profileOptions, a.profile || "")) +
      field("sync_mode", "Sync mode", selectInput("sync_mode", ["native", "direct", "gateway"], a.sync_mode || "native")) +
      "</div>";

    openModal({
      title: isEdit ? "Edit registry agent" : "Add registry agent",
      html: html,
      submitLabel: isEdit ? "Save changes" : "Create agent",
      onSave: async function (form) {
        const v = readForm(form);
        const id = isEdit ? a.id : requireValue(v.id, "ID");
        const body = {
          confirm: true,
          kind: v.kind,
          enabled: !!v.enabled,
          profile: v.profile ? v.profile : null,
          sync_mode: v.sync_mode
        };
        if (isEdit) {
          await api("/api/v1/agents/" + encodeURIComponent(id), { method: "PUT", body: body });
          setNotice("ok", "Registry agent <code>" + esc(id) + "</code> updated.");
        } else {
          body.id = id;
          await api("/api/v1/agents", { body: body });
          setNotice("ok", "Registry agent <code>" + esc(id) + "</code> created.");
        }
        await showAgents();
      }
    });
  }

  async function deleteAgent(id) {
    if (!window.confirm('Delete registry agent "' + id + '"?\n\nA registry backup will be created first.')) return;
    try {
      const res = await api("/api/v1/agents/" + encodeURIComponent(id), {
        method: "DELETE", body: { confirm: true }
      });
      setNotice("ok", "Registry agent <code>" + esc(id) + "</code> deleted." +
        (res && res.backup ? " Backup: <code>" + esc(res.backup) + "</code>" : ""));
    } catch (err) {
      setNotice("err", "<strong>Could not delete registry agent:</strong> " + errHtml(err));
    }
    await showAgents();
  }

  async function showAgents() {
    loading("agents");
    try {
      const data = await api("/api/v1/agents");
      registryAgentsCache = data.registry_agents || [];
      let html = pageHeader("Agents", "Detected local agent installations, inspect, and registry agent entries");
      html += '<div class="card"><h3>Detected agents</h3>' + table(
        ["ID", "Name", "Status", "Config paths", "Note", ""],
        (data.agents || []).map(function (a) {
          const paths = (a.installations || []).map(function (i) {
            return (i.config_paths || []).join(", ");
          }).join("; ");
          return [
            "<code>" + esc(a.id) + "</code>",
            esc(a.display_name),
            a.detected ? badge("detected", "ok") : badge("not detected", "muted"),
            paths ? "<code>" + esc(paths) + "</code>" : "—",
            esc(a.note || "—"),
            rowActions([{ label: "Inspect", attrs: 'data-inspect-agent="' + esc(a.id) + '"' }])
          ];
        })
      ) + "</div>";
      html += '<div id="inspect-panel"></div>';

      html += '<div class="card"><div class="card-head"><h3>Registry agents</h3>' +
        '<div class="page-actions"><button id="add-agent-btn" class="btn btn-primary btn-sm">Add agent</button></div>' +
        "</div>" + table(
          ["ID", "Kind", "Enabled", "Profile", "Sync mode", ""],
          registryAgentsCache.map(function (a) {
            return [
              "<code>" + esc(a.id) + "</code>",
              esc(agentKindLabel(a)),
              a.enabled ? badge("enabled", "ok") : badge("disabled", "muted"),
              a.profile ? "<code>" + esc(a.profile) + "</code>" : "—",
              esc(a.sync_mode || "native"),
              rowActions([
                { label: "Edit", attrs: 'data-edit-agent="' + esc(a.id) + '"' },
                { label: "Delete", attrs: 'data-del-agent="' + esc(a.id) + '"', danger: true }
              ])
            ];
          })
        ) + "</div>";
      setHtml(html);
      if (inspectResult) renderInspectPanel(inspectResult);

      const addBtn = document.getElementById("add-agent-btn");
      if (addBtn) addBtn.addEventListener("click", function () { openAgentModal(null); });
      view.querySelectorAll("[data-edit-agent]").forEach(function (btn) {
        btn.addEventListener("click", function () {
          const a = findById(registryAgentsCache, btn.getAttribute("data-edit-agent"));
          if (a) openAgentModal(a);
        });
      });
      view.querySelectorAll("[data-del-agent]").forEach(function (btn) {
        btn.addEventListener("click", function () { deleteAgent(btn.getAttribute("data-del-agent")); });
      });

      view.querySelectorAll("[data-inspect-agent]").forEach(function (btn) {
        btn.addEventListener("click", async function () {
          const id = btn.getAttribute("data-inspect-agent");
          const configFile = window.prompt(
            "Config file to inspect (leave blank to use detected installation):",
            ""
          );
          if (configFile === null) return;
          const body = {};
          if (configFile.trim()) body.config_file = configFile.trim();
          btn.disabled = true;
          try {
            inspectResult = await api("/api/v1/agents/" + encodeURIComponent(id) + "/inspect", { body: body });
            renderInspectPanel(inspectResult);
          } catch (err) {
            inspectResult = { error: err.message };
            renderInspectPanel(inspectResult);
          } finally {
            btn.disabled = false;
          }
        });
      });
    } catch (err) {
      showError(err);
    }
  }

  function renderInspectPanel(result) {
    const panel = document.getElementById("inspect-panel");
    if (!panel) return;
    if (result.error) {
      panel.innerHTML = '<div class="notice notice-err">' + esc(result.error) + "</div>";
      return;
    }
    let html = '<div class="card"><h3>Inspect: ' + esc(result.agent) + "</h3>";
    html += "<p>Config: <code>" + esc(result.config_file) + "</code> (" + esc(result.format) + ")</p>";
    html += "<h4>Providers</h4>" + table(
      ["ID", "Name", "Base URL", "Models", "Ownership", "Credential status"],
      (result.providers || []).map(function (p) {
        return [
          "<code>" + esc(p.id) + "</code>",
          esc(p.display_name),
          "<code>" + esc(p.base_url || "—") + "</code>",
          esc((p.models || []).join(", ") || "—"),
          esc(p.ownership),
          badge(p.credential_status, "info")
        ];
      })
    );
    html += "<h4>Credential statuses</h4>" + table(
      ["Provider", "Label", "Status"],
      (result.credentials || []).map(function (c) {
        return ["<code>" + esc(c.provider) + "</code>", esc(c.label), badge(c.status, "info")];
      })
    );
    const notes = result.notes || {};
    html += "<h4>Notes</h4><p>Conflicts:</p>" + list(notes.conflicts) + "<p>Unsupported:</p>" + list(notes.unsupported);
    html += "</div>";
    panel.innerHTML = html;
  }

  // -- Local server discovery panel (Import & Discovery tab) ----------------
  let importLocalData = null;
  let importLocalError = null;

  async function loadImportLocalDiscovery(force) {
    if (force) {
      importLocalData = null;
      importLocalError = null;
    }
    renderImportLocalDiscovery();
    try {
      importLocalData = await api("/api/v1/discovery/local");
      importLocalError = null;
    } catch (err) {
      importLocalData = null;
      importLocalError = err;
    }
    renderImportLocalDiscovery();
  }

  function renderImportLocalDiscovery() {
    const el = document.getElementById("local-discovery");
    if (!el) return;
    if (importLocalError) {
      el.innerHTML = '<div class="notice notice-err">' + esc(importLocalError.message) + "</div>";
      return;
    }
    if (!importLocalData) {
      el.innerHTML = '<p class="state">Loading local servers…</p>';
      return;
    }
    const servers = importLocalData.servers || [];
    if (!servers.length) {
      el.innerHTML = '<p class="empty">No local servers configured.</p>';
      return;
    }
    let h = "";
    const actionable = [];
    servers.forEach(function (s) {
      if (!s.reachable) {
        h +=
          '<div class="local-row local-unreachable"><p><code>' + esc(s.url) + "</code> " +
          badge("unreachable", "muted") + "</p></div>";
        return;
      }
      const drift = s.drift || {};
      const added = drift.added || [];
      const updated = drift.updated || [];
      const removed = drift.removed || [];
      if (added.length || updated.length) actionable.push(s.url);
      const models = s.models || [];
      h += '<div class="local-row">';
      h += "<p><code>" + esc(s.url) + "</code> " + badge("reachable", "ok") + " " +
        localDriftSummary(drift) + "</p>";
      h += localTelemetryLine(s.stats);
      let driftDetail = "";
      if (added.length) {
        driftDetail += '<p class="local-drift-list">Add: ' +
          added.map(function (m) { return "<code>" + esc(m) + "</code>"; }).join(", ") + "</p>";
      }
      if (updated.length) {
        driftDetail += '<p class="local-drift-list">Update: ' +
          updated.map(function (m) { return "<code>" + esc(m) + "</code>"; }).join(", ") + "</p>";
      }
      if (removed.length) {
        driftDetail += '<p class="local-drift-list">Remove (not applied here): ' +
          removed.map(function (m) { return "<code>" + esc(m) + "</code>"; }).join(", ") + "</p>";
      }
      h += driftDetail;
      if (models.length) {
        h += '<div class="local-models">' + table(
          ["Model", "Owned by", "Quantization"],
          models.map(function (m) {
            return [
              "<code>" + esc(m.id) + "</code>",
              esc(m.owned_by || "—"),
              m.quantization ? badge(m.quantization, "info") : "—"
            ];
          })
        ) + "</div>";
      } else {
        h += '<p class="empty">No models reported.</p>';
      }
      h += "</div>";
    });
    h += '<div class="row"><button id="local-apply-btn" class="btn btn-primary"' +
      (actionable.length ? "" : " disabled") + '>Apply additions/updates…</button></div>';
    el.innerHTML = h;

    const applyBtn = document.getElementById("local-apply-btn");
    if (applyBtn) {
      applyBtn.addEventListener("click", async function () {
        const urls = actionable.slice();
        if (!urls.length) return;
        if (!window.confirm(
          "Apply local discovery additions/updates for:\n" + urls.join("\n") +
          "\n\nA registry backup will be created before writing. Removals are not applied by this API (use `umr local apply`)."
        )) return;
        applyBtn.disabled = true;
        const out = document.getElementById("local-discovery-result");
        try {
          const res = await api("/api/v1/discovery/local/apply", {
            body: { confirm: true, urls: urls }
          });
          await loadImportLocalDiscovery(true);
          const target = document.getElementById("local-discovery-result") || out;
          if (target) {
            if (res.applied) {
              const added = (res.added_providers || []).join(", ");
              const updated = (res.updated_providers || []).join(", ");
              target.innerHTML =
                '<div class="notice notice-ok">Applied local discovery: ' +
                (added ? '<code>' + esc(added) + "</code> added" : "no new providers") +
                (updated ? ", <code>" + esc(updated) + "</code> updated" : "") +
                ". Backup: <code>" + esc(res.backup || "(none)") + "</code>" +
                (res.note ? '<p class="state">' + esc(res.note) + "</p>" : "") + "</div>";
            } else {
              target.innerHTML =
                '<div class="notice notice-info">Nothing to apply — local servers match the registry.' +
                (res.note ? " " + esc(res.note) : "") + "</div>";
            }
          }
        } catch (err) {
          const target = document.getElementById("local-discovery-result") || out;
          if (target) {
            target.innerHTML = '<div class="notice notice-err">' + esc(err.message) + "</div>";
          }
          if (applyBtn) applyBtn.disabled = false;
        }
      });
    }
  }

  let importPreview = null;

  async function showImport() {
    let html = pageHeader("Import & Discovery", "Preview an agent configuration import before writing anything");
    html +=
      '<div class="card"><h3>Preview import (read-only)</h3>' +
      '<p class="state">Builds an import proposal from an agent config without writing. Applying requires explicit confirmation and creates a registry backup first. Literal secrets are never persisted.</p>' +
      '<div class="row">' +
      '<div class="field"><label for="import-agent">Agent</label><select id="import-agent">' +
      '<option value="opencode">opencode</option><option value="pi">pi</option>' +
      '<option value="aider">aider</option><option value="codex">codex</option>' +
      '<option value="claude">claude</option><option value="gemini">gemini</option>' +
      "</select></div>" +
      '<div class="field"><label for="import-file">Config file</label><input id="import-file" placeholder="/path/to/opencode.jsonc"></div>' +
      '<button id="import-preview-btn" class="btn btn-primary">Preview import</button>' +
      "</div></div>";
    html += '<div id="import-result"></div>';
    html +=
      '<div class="card"><h3>Local discovery</h3>' +
      '<p class="state">Probes well-known local OpenAI-compatible servers (oMLX, llama.cpp, mlx_lm) on loopback. Read-only until you apply additions/updates.</p>' +
      '<div class="row"><button id="local-discovery-refresh-btn" class="btn">Refresh discovery</button></div>' +
      '<div id="local-discovery"><p class="state">Loading local servers…</p></div>' +
      '<div id="local-discovery-result"></div></div>';
    setHtml(html);

    const localRefreshBtn = document.getElementById("local-discovery-refresh-btn");
    if (localRefreshBtn) {
      localRefreshBtn.addEventListener("click", function () {
        loadImportLocalDiscovery(true);
      });
    }
    renderImportLocalDiscovery();
    loadImportLocalDiscovery();

    const resultEl = () => document.getElementById("import-result");
    if (importPreview) renderImportPreview();

    document.getElementById("import-preview-btn").addEventListener("click", async function () {
      const agent = document.getElementById("import-agent").value;
      const file = document.getElementById("import-file").value.trim();
      if (!file) {
        alert("Enter a config file path.");
        return;
      }
      loading("import plan");
      try {
        const data = await api("/api/v1/import/plan", { body: { agent: agent, config_file: file } });
        importPreview = { agent: agent, config_file: file, proposal: data };
        setHtml("");
        // Re-render the form with the preview (keeps inputs).
        await showImport();
      } catch (err) {
        importPreview = null;
        await showImport();
        document.getElementById("import-result").innerHTML =
          '<div class="notice notice-err">' + esc(err.message) + "</div>";
      }
    });

    function renderImportPreview() {
      const el = resultEl();
      if (!el) return;
      const data = importPreview.proposal;
      const providers = data.providers || [];
      let h = '<div class="card"><h3>Proposal</h3>';
      h += "<p>Installation: <strong>" + esc(data.installation.display_name) + "</strong> (" +
        esc(data.installation.id) + ")</p>";
      h += "<h4>Providers</h4>";
      if (!providers.length) {
        h += '<p class="empty">Nothing to show.</p>';
      } else {
        h += '<div class="row"><label><input type="checkbox" id="import-select-all" checked> ' +
          "Select all providers</label></div>";
        h += table(
          ["", "ID", "Name", "Models", "Importable credential", "Ownership"],
          providers.map(function (p) {
            const models = (p.models || []).map(function (m) {
              return "<code>" + esc(m) + "</code>";
            }).join(", ") || '<span class="empty">(provider default)</span>';
            return [
              '<input type="checkbox" class="import-provider-cb" value="' +
                esc(p.id) + '" checked>',
              "<code>" + esc(p.id) + "</code>",
              esc(p.display_name),
              models,
              p.credential_importable ? badge("yes", "ok") : badge("no", "warn"),
              esc(p.ownership)
            ];
          })
        );
      }
      h += "<h4>Credentials (status only)</h4>" + table(
        ["Provider", "Label", "Status"],
        (data.credentials || []).map(function (c) {
          return ["<code>" + esc(c.provider) + "</code>", esc(c.label), badge(c.status, "info")];
        })
      );
      const notes = data.notes || {};
      h += "<h4>Notes</h4><p>Conflicts:</p>" + list(notes.conflicts) +
        "<p>Unsupported:</p>" + list(notes.unsupported);
      h += '<div class="row"><button id="import-apply-btn" class="btn btn-primary">Apply import…</button></div>';
      h += '<div id="import-apply-result"></div>';
      h += "</div>";
      el.innerHTML = h;

      const applyBtn = document.getElementById("import-apply-btn");
      const selectAll = document.getElementById("import-select-all");
      const boxes = function () {
        return Array.from(document.querySelectorAll(".import-provider-cb"));
      };
      function syncSelection() {
        const all = boxes();
        const checked = all.filter(function (cb) { return cb.checked; });
        if (selectAll) {
          selectAll.checked = all.length > 0 && checked.length === all.length;
          selectAll.indeterminate = checked.length > 0 && checked.length < all.length;
        }
        if (applyBtn) applyBtn.disabled = checked.length === 0;
      }
      boxes().forEach(function (cb) {
        cb.addEventListener("change", syncSelection);
      });
      if (selectAll) {
        selectAll.addEventListener("change", function () {
          boxes().forEach(function (cb) { cb.checked = selectAll.checked; });
          syncSelection();
        });
      }
      syncSelection();

      if (!applyBtn) return;
      applyBtn.addEventListener("click", async function () {
        const btn = applyBtn;
        const file = importPreview.config_file;
        const agent = importPreview.agent;
        const selected = boxes().filter(function (cb) { return cb.checked; })
          .map(function (cb) { return cb.value; });
        if (!selected.length) return;
        if (!window.confirm(
          "Apply import from " + file + " for " + selected.length + " provider(s) (" +
          selected.join(", ") + ")?\n\nA registry backup will be created first. Literal secrets will be skipped."
        )) return;
        btn.disabled = true;
        try {
          const res = await api("/api/v1/import/apply", {
            body: {
              agent: agent,
              config_file: file,
              confirm: true,
              providers: selected
            }
          });
          const out = document.getElementById("import-apply-result");
          const applied = res.selected_providers && res.selected_providers.length
            ? esc(res.selected_providers.join(", "))
            : esc(selected.join(", "));
          out.innerHTML =
            '<div class="notice notice-ok">Import applied for provider(s) <code>' +
            applied + "</code>: " +
            esc(res.added_providers) + " provider(s), " + esc(res.added_deployments) +
            " deployment(s), " + esc(res.added_models || 0) +
            " model(s). Backup: <code>" + esc(res.backup || "(none)") + "</code>" +
            (res.conflicts && res.conflicts.length
              ? '<div class="notice notice-warn">Unresolved conflicts:' + list(res.conflicts) + "</div>"
              : "") +
            "</div>";
        } catch (err) {
          document.getElementById("import-apply-result").innerHTML =
            '<div class="notice notice-err">' + esc(err.message) + "</div>";
          btn.disabled = false;
        }
      });
    }
  }

  let syncPreview = null;
  let syncBackups = [];

  async function showSync() {
    let html = pageHeader("Sync History", "Preview, apply and roll back agent configuration sync");
    html +=
      '<div class="card"><h3>Preview sync (read-only)</h3>' +
      '<div class="row">' +
      '<div class="field"><label for="sync-agent">Agent</label><select id="sync-agent">' +
      '<option value="opencode">opencode</option><option value="pi">pi</option></select></div>' +
      '<div class="field"><label for="sync-config">Agent config</label><input id="sync-config" placeholder="/path/to/opencode.jsonc"></div>' +
      '<div class="field"><label for="sync-ownership">Ownership</label><select id="sync-ownership">' +
      '<option value="umr">umr</option><option value="shared">shared</option>' +
      '<option value="user">user</option><option value="unknown">unknown</option></select></div>' +
      '<button id="sync-plan-btn" class="btn btn-primary">Preview plan</button>' +
      '<button id="sync-backups-btn" class="btn">List backups</button>' +
      "</div><div id=\"sync-result\"></div><div id=\"sync-rollback\"></div></div>";
    html += '<div class="card"><h3>Recent runs</h3><div id="sync-runs"></div></div>';
    setHtml(html);

    api("/api/v1/sync/history").then(function (h) {
      const el = document.getElementById("sync-runs");
      if (!el) return;
      const runs = (h.runs || []).slice().reverse();
      el.innerHTML = table(
        ["Kind", "When (unix)", "Detail"],
        runs.map(function (r) {
          return [esc(r.kind), esc(r.at), "<code>" + esc(JSON.stringify(r.detail)) + "</code>"];
        })
      );
    }).catch(function () {});

    if (syncPreview) renderSyncPreview();

    document.getElementById("sync-plan-btn").addEventListener("click", async function () {
      const agent = document.getElementById("sync-agent").value;
      const config = document.getElementById("sync-config").value.trim();
      const ownership = document.getElementById("sync-ownership").value;
      if (!config) {
        alert("Enter the agent config path.");
        return;
      }
      loading("sync plan");
      try {
        const data = await api("/api/v1/sync/plan", {
          body: { agent: agent, agent_config: config, ownership: ownership }
        });
        syncPreview = { agent: agent, config: config, ownership: ownership, plan: data };
        await showSync();
      } catch (err) {
        syncPreview = null;
        await showSync();
        document.getElementById("sync-result").innerHTML =
          '<div class="notice notice-err">' + esc(err.message) + "</div>";
      }
    });

    document.getElementById("sync-backups-btn").addEventListener("click", async function () {
      const config = document.getElementById("sync-config").value.trim();
      if (!config) {
        alert("Enter the agent config path.");
        return;
      }
      try {
        const h = await api("/api/v1/sync/history?agent_config=" + encodeURIComponent(config));
        syncBackups = h.backups || [];
        renderRollback(config);
      } catch (err) {
        document.getElementById("sync-rollback").innerHTML =
          '<div class="notice notice-err">' + esc(err.message) + "</div>";
      }
    });

    function renderSyncPreview() {
      const el = document.getElementById("sync-result");
      if (!el) return;
      const plan = syncPreview.plan;
      let h = "<h4>Plan</h4>";
      h += "<p>Ownership: <code>" + esc(plan.ownership) + "</code> · Changes: " +
        esc((plan.changes || []).length) + "</p>";
      h += table(
        ["Kind", "Target", "Ownership", "Description"],
        (plan.changes || []).map(function (c) {
          return [badge(c.kind, "info"), "<code>" + esc(c.target) + "</code>", esc(c.ownership), esc(c.description)];
        })
      );
      if (plan.conflicts && plan.conflicts.length) {
        h += '<div class="notice notice-err">Conflicts (apply blocked):' + list(plan.conflicts) + "</div>";
      } else {
        h += '<div class="row"><button id="sync-apply-btn" class="btn btn-primary">Apply sync…</button></div>';
      }
      if (plan.warnings && plan.warnings.length) {
        h += '<div class="notice notice-warn">Warnings:' + list(plan.warnings) + "</div>";
      }
      h += '<div id="sync-apply-result"></div>';
      el.innerHTML = h;
      const applyBtn = document.getElementById("sync-apply-btn");
      if (applyBtn) {
        applyBtn.addEventListener("click", async function () {
          const p = syncPreview;
          if (!window.confirm(
            "Apply sync to " + p.config + "?\n\nA backup of the agent config will be created before writing."
          )) return;
          applyBtn.disabled = true;
          try {
            const res = await api("/api/v1/sync/apply", {
              body: {
                agent: p.agent,
                agent_config: p.config,
                ownership: p.ownership,
                confirm: true
              }
            });
            const backups = (res.backups || []).map(function (b) { return b.id; }).join(", ");
            document.getElementById("sync-apply-result").innerHTML =
              '<div class="notice notice-ok">Sync applied: ' + esc(res.changes.length) +
              " change(s). Backup id(s): <code>" + esc(backups || "(none)") + "</code></div>";
            // Refresh rollback list for this config.
            try {
              const h = await api("/api/v1/sync/history?agent_config=" + encodeURIComponent(p.config));
              syncBackups = h.backups || [];
              renderRollback(p.config);
            } catch (_) {}
          } catch (err) {
            document.getElementById("sync-apply-result").innerHTML =
              '<div class="notice notice-err">' + esc(err.message) + "</div>";
            applyBtn.disabled = false;
          }
        });
      }
    }

    function renderRollback(config) {
      const el = document.getElementById("sync-rollback");
      if (!el) return;
      let h = "<h4>Rollback</h4>";
      if (!syncBackups.length) {
        h += '<p class="empty">No backups found for this config.</p>';
        el.innerHTML = h;
        return;
      }
      h += '<div class="row"><div class="field"><label for="rollback-id">Backup</label><select id="rollback-id">';
      syncBackups.forEach(function (b) {
        h += '<option value="' + esc(b.id) + '">' + esc(b.id) + " (" +
          esc((b.files || []).join(", ")) + ")</option>";
      });
      h += '</select></div><button id="rollback-btn" class="btn btn-danger">Rollback…</button></div>';
      el.innerHTML = h;
      document.getElementById("rollback-btn").addEventListener("click", async function () {
        const backupId = document.getElementById("rollback-id").value;
        const agent = document.getElementById("sync-agent").value;
        if (!window.confirm(
          "Restore " + config + " from backup " + backupId + "?\n\nThis overwrites the current agent config."
        )) return;
        try {
          await api("/api/v1/sync/rollback", {
            body: {
              agent: agent,
              agent_config: config,
              backup_id: backupId,
              confirm: true
            }
          });
          el.innerHTML = '<div class="notice notice-ok">Rolled back from backup <code>' +
            esc(backupId) + "</code>.</div>";
        } catch (err) {
          el.innerHTML = '<div class="notice notice-err">' + esc(err.message) + "</div>";
        }
      });
    }
  }

  // -- Settings (native macOS-style two-pane screen) -------------------------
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
    profiles: [],
    profilesError: null,
    openrouterStatus: null,
    openrouterError: null,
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
    let html = "";

    if (!g && settingsState.gatewayError) {
      html += '<div class="notice notice-warn">Gateway status unavailable: ' + errHtml(settingsState.gatewayError) + "</div>";
    }
    if (!s && settingsState.settingsError) {
      html += '<div class="notice notice-err">Could not load settings: ' + errHtml(settingsState.settingsError) + "</div>";
    }

    html += settingsSection("Gateway status",
      settingsRow("Running status", "Loopback OpenAI-compatible inference gateway",
        running ? badge("Running", "ok") : badge("Stopped", "muted")) +
      settingsRow("URL", "Loopback endpoint while the gateway is running",
        '<span class="settings-row-value">' + (running && url ? "<code>" + esc(url) + "</code>" : '<span class="settings-value-empty">Not running</span>') + "</span>") +
      settingsRow("Default port", "Gateway listens on loopback only",
        '<span class="settings-row-value"><code>' + esc(gwPort) + "</code></span>")
    );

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

  function wireSettingsPane(pane) {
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
    if (!window.confirm(nextVal ? 'Set default profile to "' + nextVal + '"?' : "Clear the default profile?")) {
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
      orFetchStatus()
    ]);
    if (activeTab !== "settings") return;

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

    settingsState.paneNotice = null;
    renderSettings();
  }

  // -- Usage telemetry & retention settings ----------------------------------
  //
  // Planned API contracts (all GETs read-only; UI tolerates 404/errors and
  // renders inline notices, so the screen never breaks when routes are not
  // enabled yet). Shapes assumed, with tolerant field aliases:
  //
  //   GET /api/v1/usage/summary
  //     {
  //       totals|facts: {
  //         requests, total_tokens, input_tokens, output_tokens,
  //         cache_read_tokens, input_output_ratio, cache_hit_rate (0..1),
  //         actual_spend, estimated_spend|estimated_list,
  //         outcomes: {completed, failed}, cost_per_task, requests_per_task
  //       },
  //       currency_totals: { actual_spend: {USD: amount}, estimated_list: {...},
  //                          fixed_charges: {...}, total_spend: {...} },
  //       allowance: { rolling|rolling_5h|weekly|monthly: {percent, resetsAt, status} },
  //       comparison: { ...see comparison shape below... }
  //     }
  //     Money maps may be {USD: 0.0123}, {USD: {nanos: 1230000}}, a single
  //     CurrencyAmount {currency, nanos|amount}, or an array of those. Integer
  //     magnitudes >= 100000 in a bare numeric map are treated as nano-units;
  //     `_nanos` fields / `nanos` members are always divided by 1e9. Currency
  //     keys are never mixed; unknown/null becomes `unspecified`.
  //
  //   GET /api/v1/usage/reports?dimension=<overall|provider|model|agent|project|
  //       subagent|session|task>&period=<daily|weekly|monthly>[&from=YYYY-MM-DD&to=YYYY-MM-DD]
  //     { rows|groups|buckets: [{ key|group|label|bucket, requests,
  //         total_tokens, input_tokens, output_tokens, cache_read_tokens,
  //         input_output_ratio, cache_hit_rate, actual_spend|actual_cost,
  //         estimated_spend|estimated_list, allowance|allowance_consumption,
  //         outcomes: {completed, failed}, cost_per_task, requests_per_task,
  //         inferred: {...} }], facts: {...}, inferred: {...},
  //       currency_totals: {...}, comparison: {...} }
  //     A bare array of rows is also accepted. cost_per_task / requests_per_task
  //     are flagged as `inferred` and rendered with a leading `~`; missing task
  //     outcomes render as `—` (never 0).
  //
  //   GET /api/v1/usage/allowances
  //     { allowances|windows|snapshots: [{ provider_id, window:
  //         rolling_5h|weekly|monthly, percent_consumed|percent (0..100),
  //         resets_at|resetsAt, status, rate_limit_status }],
  //       fixed_charges: [{ provider_id, period_start, period_end,
  //         amount_nanos|amount, currency, charge_kind, source }] }
  //     Object maps keyed by window (rolling/weekly/monthly) are also accepted.
  //   GET /api/v1/usage/fixed-charges -> { fixed_charges|charges: [...] }
  //     (only used when the allowances response does not include them; 404 is
  //     ignored silently because the route is optional).
  //
  //   GET /api/v1/usage/integrations
  //     { integrations|records|compatibilities: [{ agent|agent_id|display_name,
  //         vendor|agent_vendor, method|integration_methods, os|supported_os,
  //         versions|supported_versions, telemetry_fields|capabilities,
  //         subagent|subagent_support, provider_flexibility,
  //         local_models|local_model_support,
  //         status: Planned|Researching|Experimental|Supported|Deprecated,
  //         last_verified, docs|docs_links }] }
  //
  //   Comparison object (read from summary/report `comparison`, `compare`,
  //   `go_vs_openrouter`; also `facts.comparison`):
  //     { go|opencode_go: { requests, allowance_percent|percent_consumed,
  //                         equivalent_list_value|estimated_list_value|
  //                         allowance_cost_equiv, fixed_charges },
  //       openrouter|payg: { requests, actual_spend|actual_cost },
  //       combined: { requests, actual_spend, fixed_charges,
  //                   total_spend|total (= actual + fixed; estimates excluded) },
  //       mixed_usage_warning|warning: string }
  //   All money members accept the same currency-map/CurrencyAmount forms.
  //
  //   POST /api/v1/usage/prune {confirm:true}
  //     -> { events_pruned|events_deleted|events, snapshots_pruned|
  //          snapshots_deleted|snapshots, ... }

  const USAGE_DIMENSIONS = [
    { value: "overall", label: "Overall" },
    { value: "provider", label: "Provider" },
    { value: "model", label: "Model" },
    { value: "agent", label: "Coding agent" },
    { value: "project", label: "Project" },
    { value: "subagent", label: "Subagent" },
    { value: "session", label: "Session" },
    { value: "task", label: "Task" }
  ];
  const USAGE_PERIODS = [
    { value: "daily", label: "Daily" },
    { value: "weekly", label: "Weekly" },
    { value: "monthly", label: "Monthly" }
  ];
  const USAGE_WINDOW_LABELS = {
    rolling: "Rolling 5h",
    rolling_5h: "Rolling 5h",
    "5h": "Rolling 5h",
    weekly: "Weekly",
    monthly: "Monthly"
  };

  const usageState = {
    dimension: "overall",
    period: "daily",
    from: "",
    to: "",
    loaded: false,
    loading: false,
    reportsLoading: false,
    requestId: 0,
    reportsRequestId: 0,
    summary: null,
    summaryError: null,
    reports: null,
    reportsError: null,
    allowances: null,
    allowancesError: null,
    fixedCharges: null,
    integrations: null,
    integrationsError: null
  };

  function usageIsMissing(err) {
    return !!(err && (err.status === 404 || err.status === 405 || err.status === 501));
  }

  function usageRetryNotice(err, label) {
    const what = label || "Usage telemetry";
    const missing = usageIsMissing(err);
    const msg = missing
      ? esc(what) + " is unavailable (API not enabled yet). Retry once the usage routes are enabled."
      : "Could not load " + esc(what) + ": " + errHtml(err);
    return (
      '<div class="notice notice-' + (missing ? "info" : "err") + ' usage-notice">' + msg +
      ' <button type="button" class="btn btn-sm usage-retry-btn" data-usage-retry="all">Retry</button></div>'
    );
  }

  function usageAsObj(v) {
    return v && typeof v === "object" && !Array.isArray(v) ? v : {};
  }

  function usagePickRaw(obj, keys) {
    if (!obj || typeof obj !== "object") return undefined;
    for (let i = 0; i < keys.length; i++) {
      const v = obj[keys[i]];
      if (v !== undefined && v !== null && v !== "") return v;
    }
    return undefined;
  }

  function usagePickNumber(obj, keys) {
    if (!obj || typeof obj !== "object") return null;
    for (let i = 0; i < keys.length; i++) {
      const v = obj[keys[i]];
      if (v === undefined || v === null || v === "") continue;
      if (typeof v === "number" && isFinite(v)) return v;
      if (typeof v === "string" && v.trim() !== "" && isFinite(Number(v))) return Number(v);
      if (typeof v === "object" && v.nanos !== undefined) {
        const n = Number(v.nanos);
        if (isFinite(n)) return n;
      }
    }
    return null;
  }

  function usageNanosScale(n) {
    // Mirrors the money-map heuristic: integer magnitudes >= 100000 are
    // assumed to be nano-units (~$0.0001), smaller values are major units.
    if (Number.isInteger(n) && Math.abs(n) >= 100000) return n / 1e9;
    return n;
  }

  function usageToNanosAmount(v) {
    const n = typeof v === "number" ? v : Number(v);
    if (!isFinite(n)) return null;
    return n / 1e9;
  }

  function usageToAmount(v) {
    if (v === null || v === undefined || v === "") return null;
    if (typeof v === "object") {
      if (v.nanos !== undefined) return usageToNanosAmount(v.nanos);
      if (v.amount_nanos !== undefined) return usageToNanosAmount(v.amount_nanos);
      if (v.amount !== undefined) return usageToAmount(v.amount);
      if (v.value !== undefined) return usageToAmount(v.value);
      return null;
    }
    const n = typeof v === "number" ? v : Number(v);
    if (!isFinite(n)) return null;
    return usageNanosScale(n);
  }

  function usageMoneyList(raw) {
    if (raw === null || raw === undefined || raw === "") return [];
    if (typeof raw === "number" || typeof raw === "string") {
      const n = Number(raw);
      if (!isFinite(n)) return [];
      return [{ currency: "unspecified", amount: usageNanosScale(n) }];
    }
    if (Array.isArray(raw)) {
      // Already-normalised [{currency, amount}] list (from usageMetrics / callers).
      if (raw.length && raw.every(function (it) {
        return it && typeof it === "object" && typeof it.currency === "string" &&
          typeof it.amount === "number" && it.nanos === undefined && it.amount_nanos === undefined;
      })) {
        return raw;
      }
      const out = [];
      raw.forEach(function (it) {
        if (!it || typeof it !== "object") return;
        let amt = null;
        if (it.nanos !== undefined) amt = usageToNanosAmount(it.nanos);
        else if (it.amount_nanos !== undefined) amt = usageToNanosAmount(it.amount_nanos);
        else if (it.amount !== undefined) amt = usageToAmount(it.amount);
        else if (it.value !== undefined) amt = usageToAmount(it.value);
        if (amt !== null && isFinite(amt)) {
          out.push({ currency: usageCurrencyLabel(it.currency), amount: amt });
        }
      });
      return out;
    }
    if (typeof raw === "object") {
      if (raw.by_currency && typeof raw.by_currency === "object") return usageMoneyList(raw.by_currency);
      if (raw.currency !== undefined && (raw.nanos !== undefined || raw.amount !== undefined || raw.value !== undefined || raw.amount_nanos !== undefined)) {
        const amt = raw.nanos !== undefined ? usageToNanosAmount(raw.nanos)
          : raw.amount_nanos !== undefined ? usageToNanosAmount(raw.amount_nanos)
            : usageToAmount(raw.amount !== undefined ? raw.amount : raw.value);
        return amt !== null && isFinite(amt) ? [{ currency: usageCurrencyLabel(raw.currency), amount: amt }] : [];
      }
      // Currency map { USD: 0.0123, EUR: {nanos: ...} }.
      const out = [];
      Object.keys(raw).forEach(function (k) {
        if (["nanos", "amount", "value", "amount_nanos", "by_currency", "currency"].indexOf(k) !== -1) return;
        const v = raw[k];
        let amt = null;
        if (v && typeof v === "object") {
          if (v.nanos !== undefined) amt = usageToNanosAmount(v.nanos);
          else if (v.amount_nanos !== undefined) amt = usageToNanosAmount(v.amount_nanos);
          else amt = usageToAmount(v.amount !== undefined ? v.amount : v.value);
        } else {
          amt = usageToAmount(v);
        }
        if (amt !== null && isFinite(amt)) {
          out.push({ currency: usageCurrencyLabel(k), amount: amt });
        }
      });
      out.sort(function (a, b) { return a.currency.localeCompare(b.currency); });
      return out;
    }
    return [];
  }

  function usageCurrencyLabel(c) {
    const s = c === null || c === undefined ? "" : String(c).trim();
    if (!s || s.toLowerCase() === "null" || s.toLowerCase() === "none" || s.toLowerCase() === "unknown") return "unspecified";
    return s;
  }

  function usagePickMoney(obj, keys) {
    if (!obj || typeof obj !== "object") return null;
    const sources = [];
    if (obj.currency_totals && typeof obj.currency_totals === "object") sources.push(obj.currency_totals);
    if (obj.totals && typeof obj.totals === "object") sources.push(obj.totals);
    if (obj.facts && typeof obj.facts === "object") sources.push(obj.facts);
    sources.push(obj);
    for (let s = 0; s < sources.length; s++) {
      const src = sources[s];
      for (let i = 0; i < keys.length; i++) {
        const k = keys[i];
        if (!src || src[k] === undefined || src[k] === null) continue;
        let raw = src[k];
        if (k.indexOf("_nanos") !== -1) {
          if (typeof raw === "number" || typeof raw === "string") {
            raw = [{ currency: "unspecified", nanos: raw }];
          } else if (raw && typeof raw === "object" && !Array.isArray(raw) && raw.currency === undefined) {
            raw = Object.keys(raw).map(function (c) { return { currency: c, nanos: raw[c] }; });
          }
        }
        const list = usageMoneyList(raw);
        if (list.length) return list;
      }
    }
    return null;
  }

  function usageFmtAmount(n) {
    if (n === null || n === undefined) return "—";
    const v = Number(n);
    if (!isFinite(v)) return "—";
    const abs = Math.abs(v);
    if (abs === 0) return "0.00";
    if (abs < 0.0001) return v.toFixed(6);
    if (abs < 1) return v.toFixed(4);
    return v.toFixed(2);
  }

  function usageMoneyHtml(raw) {
    const list = usageMoneyList(raw);
    if (!list.length) return "—";
    return '<span class="currency-list">' + list.map(function (m) {
      return '<span class="currency-badge">' + esc(m.currency) + " " + esc(usageFmtAmount(m.amount)) + "</span>";
    }).join(" ") + "</span>";
  }

  function usageFmtRatio(v) {
    if (v === null || v === undefined) return "—";
    const n = Number(v);
    if (!isFinite(n)) return "—";
    return n.toFixed(2);
  }

  function usageFmtCacheRate(v) {
    if (v === null || v === undefined) return "—";
    const n = Number(v);
    if (!isFinite(n)) return "—";
    // Normalised to a 0..1 fraction; tolerate percentage values > 1.
    const frac = n > 1 ? n / 100 : n;
    return (frac * 100).toFixed(1).replace(/\.0$/, "") + "%";
  }

  function usageFmtPercent(v) {
    if (v === null || v === undefined) return "—";
    const n = Number(v);
    if (!isFinite(n)) return "—";
    return (n % 1 === 0 ? String(n) : n.toFixed(1)) + "%";
  }

  function usageFmtTimestamp(value) {
    if (value === null || value === undefined || value === "") return "—";
    let ms = null;
    if (typeof value === "number" && isFinite(value)) {
      ms = value < 1e12 ? value * 1000 : value;
    } else {
      const s = String(value).trim();
      if (/^\d+(\.\d+)?$/.test(s)) {
        const n = Number(s);
        ms = n < 1e12 ? n * 1000 : n;
      } else {
        const d = new Date(s);
        if (!isNaN(d.getTime())) ms = d.getTime();
      }
    }
    if (ms !== null) {
      const d = new Date(ms);
      if (!isNaN(d.getTime())) {
        try {
          return d.toLocaleString(undefined, { year: "numeric", month: "short", day: "2-digit", hour: "2-digit", minute: "2-digit" });
        } catch (_) { return d.toISOString(); }
      }
    }
    return String(value);
  }

  function usageHumanize(v) {
    const s = String(v === undefined || v === null ? "" : v).trim();
    if (!s) return "";
    return s.replace(/[_\-]+/g, " ").replace(/([a-z0-9])([A-Z])/g, "$1 $2").replace(/\s+/g, " ").toLowerCase();
  }

  function usageTitleCase(v) {
    const s = String(v === undefined || v === null ? "" : v).trim();
    if (!s) return "";
    return s.charAt(0).toUpperCase() + s.slice(1);
  }

  function usageFactsSource(obj) {
    if (!obj || typeof obj !== "object") return {};
    const base = Object.assign({}, obj);
    if (obj.facts && typeof obj.facts === "object" && !Array.isArray(obj.facts)) {
      return Object.assign(base, obj.facts);
    }
    if (obj.totals && typeof obj.totals === "object" && !Array.isArray(obj.totals)) {
      return Object.assign(base, obj.totals);
    }
    return base;
  }

  function usageMetrics(obj) {
    const src = usageFactsSource(obj);
    const inferredRaw = usageAsObj(obj && obj.inferred);
    const srcInferred = usageAsObj(src.inferred);
    const inf = Object.keys(inferredRaw).length ? inferredRaw : srcInferred;

    const requests = usagePickNumber(src, ["requests", "request_count", "count"]);
    const totalTokens = usagePickNumber(src, ["total_tokens", "tokens", "tokens_total"]);
    const inputTokens = usagePickNumber(src, ["input_tokens", "tokens_input", "prompt_tokens", "input"]);
    const outputTokens = usagePickNumber(src, ["output_tokens", "tokens_output", "completion_tokens", "output"]);
    const cacheRead = usagePickNumber(src, ["cache_read_tokens", "cache_read", "tokens_cache_read", "cache_read_input_tokens", "cached_tokens"]);

    let ioRatio = usagePickNumber(src, ["input_output_ratio", "io_ratio", "input_to_output_ratio", "input_output"]);
    if (ioRatio === null && inputTokens !== null && outputTokens !== null && outputTokens > 0) {
      ioRatio = inputTokens / outputTokens;
    }
    let cacheHitRate = usagePickNumber(src, ["cache_hit_rate", "cache_hit_ratio", "cache_hit", "cache_ratio"]);
    if (cacheHitRate === null && cacheRead !== null && inputTokens !== null && (inputTokens + cacheRead) > 0) {
      cacheHitRate = cacheRead / (inputTokens + cacheRead);
    }

    const actualSpend = usagePickMoney(obj, ["actual_spend", "actual_cost", "actual_cost_nanos", "actual"]);
    const estimatedSpend = usagePickMoney(obj, ["estimated_spend", "estimated_list", "estimated_list_value", "estimated_cost", "estimated_cost_nanos", "estimate"]);

    const outcomeSrc = usageAsObj(src.outcomes);
    const objOutcomes = usageAsObj(obj && obj.outcomes);
    let completed = usagePickNumber(outcomeSrc, ["completed", "completed_tasks", "tasks_completed", "success"]);
    let failed = usagePickNumber(outcomeSrc, ["failed", "failed_tasks", "tasks_failed", "failure"]);
    if (completed === null && Object.keys(objOutcomes).length) {
      completed = usagePickNumber(objOutcomes, ["completed", "completed_tasks", "tasks_completed", "success"]);
    }
    if (failed === null && Object.keys(objOutcomes).length) {
      failed = usagePickNumber(objOutcomes, ["failed", "failed_tasks", "tasks_failed", "failure"]);
    }
    if (completed === null) completed = usagePickNumber(src, ["completed_tasks", "tasks_completed", "outcomes_completed"]);
    if (failed === null) failed = usagePickNumber(src, ["failed_tasks", "tasks_failed", "outcomes_failed"]);

    const costPerTaskRaw = usagePickRaw(inf, ["cost_per_task", "cost_per_completed_task", "cost_per_task_value"]);
    const costPerTask = costPerTaskRaw !== undefined ? costPerTaskRaw
      : usagePickRaw(src, ["cost_per_task", "cost_per_completed_task"]);
    const requestsPerTaskRaw = usagePickRaw(inf, ["requests_per_task", "requests_per_completed_task"]);
    const requestsPerTask = requestsPerTaskRaw !== undefined ? requestsPerTaskRaw
      : usagePickRaw(src, ["requests_per_task", "requests_per_completed_task"]);

    return {
      requests: requests,
      totalTokens: totalTokens,
      inputTokens: inputTokens,
      outputTokens: outputTokens,
      cacheRead: cacheRead,
      ioRatio: ioRatio,
      cacheHitRate: cacheHitRate,
      actualSpend: actualSpend,
      estimatedSpend: estimatedSpend,
      completed: completed,
      failed: failed,
      hasOutcomes: completed !== null || failed !== null,
      costPerTask: costPerTask === undefined ? null : costPerTask,
      requestsPerTask: requestsPerTask === undefined ? null : requestsPerTask
    };
  }

  function usageCount(v) {
    if (v === null || v === undefined || v === "") return "—";
    const n = Number(v);
    return isFinite(n) ? fmtNum(n) : esc(String(v));
  }

  // ---- Usage tab: loaders --------------------------------------------------

  function usageReportsUrl() {
    const params = [
      "dimension=" + encodeURIComponent(usageState.dimension),
      "period=" + encodeURIComponent(usageState.period)
    ];
    if (usageState.from) params.push("from=" + encodeURIComponent(usageState.from));
    if (usageState.to) params.push("to=" + encodeURIComponent(usageState.to));
    return "/api/v1/usage/reports?" + params.join("&");
  }

  async function showUsage() {
    const allId = ++usageState.requestId;
    usageState.reportsRequestId += 1;
    usageState.loading = true;
    usageState.reportsLoading = false;
    if (!usageState.loaded) loading("usage");
    else renderUsage();

    // The OpenRouter panel loads independently so the existing usage cards
    // render immediately even when the OpenRouter routes are not enabled.
    loadOpenRouter(false);

    const results = await Promise.allSettled([
      api("/api/v1/usage/summary"),
      api(usageReportsUrl()),
      api("/api/v1/usage/allowances"),
      api("/api/v1/usage/integrations"),
      api("/api/v1/usage/fixed-charges")
    ]);
    if (allId !== usageState.requestId || activeTab !== "usage") return;

    const summary = results[0];
    usageState.summary = summary.status === "fulfilled" ? (summary.value || null) : null;
    usageState.summaryError = summary.status === "rejected" ? summary.reason : null;

    const reports = results[1];
    usageState.reports = reports.status === "fulfilled" ? (reports.value || null) : null;
    usageState.reportsError = reports.status === "rejected" ? reports.reason : null;

    const allowances = results[2];
    usageState.allowances = allowances.status === "fulfilled" ? (allowances.value || null) : null;
    usageState.allowancesError = allowances.status === "rejected" ? allowances.reason : null;

    const integrations = results[3];
    usageState.integrations = integrations.status === "fulfilled" ? (integrations.value || null) : null;
    usageState.integrationsError = integrations.status === "rejected" ? integrations.reason : null;

    // Fixed charges are optional: a 404/error is ignored silently and only
    // used when the allowances response did not already include them.
    const fixed = results[4];
    usageState.fixedCharges = fixed.status === "fulfilled" ? (fixed.value || null) : null;

    usageState.loading = false;
    usageState.loaded = true;
    renderUsage();
  }

  async function refreshUsageReports() {
    if (activeTab !== "usage") return;
    const id = ++usageState.reportsRequestId;
    usageState.reportsLoading = true;
    renderUsage();
    try {
      const data = await api(usageReportsUrl());
      if (id !== usageState.reportsRequestId || activeTab !== "usage") return;
      usageState.reports = data || null;
      usageState.reportsError = null;
    } catch (err) {
      if (id !== usageState.reportsRequestId || activeTab !== "usage") return;
      usageState.reports = null;
      usageState.reportsError = err;
    }
    usageState.reportsLoading = false;
    if (id === usageState.reportsRequestId && activeTab === "usage") renderUsage();
  }

  // ---- Usage tab: extraction helpers ---------------------------------------

  function usageAllowanceWindows(data) {
    if (!data) return [];
    if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
    if (typeof data !== "object") return [];
    const listKeys = ["allowances", "windows", "snapshots", "items", "data", "results"];
    for (let i = 0; i < listKeys.length; i++) {
      if (Array.isArray(data[listKeys[i]])) return data[listKeys[i]];
    }
    const src = (data.allowances && typeof data.allowances === "object" && !Array.isArray(data.allowances)) ? data.allowances : data;
    if (Array.isArray(src.windows)) return src.windows;
    if (src.allowances && Array.isArray(src.allowances)) return src.allowances;
    const out = [];
    ["rolling", "rolling_5h", "weekly", "monthly"].forEach(function (k) {
      if (src[k] && typeof src[k] === "object" && !Array.isArray(src[k])) {
        const item = Object.assign({}, src[k]);
        if (!item.window) item.window = k;
        out.push(item);
      }
    });
    return out;
  }

  function usageAllowancePercent(w) {
    if (!w || typeof w !== "object") return null;
    return usagePickNumber(w, ["percent_consumed", "percent", "used_percent", "consumption_percent", "allowance_percent"]);
  }

  function usageAllowanceSummaryHtml() {
    const windows = usageAllowanceWindows(usageState.allowances);
    if (!windows.length) return "—";
    const parts = [];
    windows.slice(0, 4).forEach(function (w) {
      const label = usageWindowLabel(w);
      const pct = usageAllowancePercent(w);
      if (pct === null) return;
      parts.push('<span class="currency-badge">' + esc(label) + " " + esc(usageFmtPercent(pct)) + "</span>");
    });
    if (!parts.length) return "—";
    return '<span class="usage-allowance-summary">' + parts.join(" ") + "</span>";
  }

  function usageWindowLabel(w) {
    const raw = w && (w.window || w.window_kind || w.kind || w.name);
    const key = String(raw === undefined || raw === null ? "" : raw).trim().toLowerCase();
    if (!key) return "Allowance";
    if (USAGE_WINDOW_LABELS[key]) return USAGE_WINDOW_LABELS[key];
    return usageTitleCase(key.replace(/[_\-]+/g, " "));
  }

  function usageAllowanceStatusKind(status) {
    const s = String(status === undefined || status === null ? "" : status).trim().toLowerCase();
    if (!s) return "muted";
    if (s === "ok" || s === "normal" || s === "healthy" || s === "active" || s === "available") return "ok";
    if (s === "rate_limited" || s === "rate-limited" || s === "limited" || s === "exceeded" || s === "exhausted" || s === "blocked") return "err";
    if (s === "warning" || s === "warn" || s === "near_limit" || s === "degraded") return "warn";
    return "muted";
  }

  function usageStatusBadge(status) {
    const s = String(status === undefined || status === null ? "" : status).trim();
    if (!s) return "";
    return badge(usageTitleCase(s.replace(/[_\-]+/g, " ")), usageAllowanceStatusKind(s));
  }

  function usageFixedChargeList(data) {
    if (!data) return [];
    if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
    if (typeof data !== "object") return [];
    const keys = ["fixed_charges", "charges", "items", "records"];
    for (let i = 0; i < keys.length; i++) {
      const v = data[keys[i]];
      if (Array.isArray(v)) return v;
      if (v && typeof v === "object") {
        return Object.keys(v).map(function (k) {
          const item = v[k];
          if (item && typeof item === "object" && !Array.isArray(item)) return Object.assign({ currency: k }, item);
          return { currency: k, amount: item };
        });
      }
    }
    return [];
  }

  function usageFixedCharges() {
    if (usageState.allowances && usageState.allowances.fixed_charges !== undefined) {
      return usageFixedChargeList(usageState.allowances);
    }
    return usageFixedChargeList(usageState.fixedCharges);
  }

  function usageReportRows(data) {
    if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
    if (!data || typeof data !== "object") return [];
    const keys = ["rows", "groups", "buckets", "items", "results", "data"];
    for (let i = 0; i < keys.length; i++) {
      if (Array.isArray(data[keys[i]])) return data[keys[i]];
    }
    return [];
  }

  function usageRowKey(row) {
    const v = usagePickRaw(row, ["group", "key", "label", "bucket", "period", "name", "dimension_value", "id"]);
    if (v === undefined) return "—";
    if (typeof v === "object") return usageHumanize(usagePickRaw(v, ["key", "label", "name", "value"]) || "");
    return String(v);
  }

  function usageAllowanceCell(row) {
    const src = usageFactsSource(row);
    const inf = usageAsObj(row && row.inferred);
    const candidates = [src, inf];
    for (let s = 0; s < candidates.length; s++) {
      const obj = candidates[s];
      if (!obj) continue;
      const raw = usagePickRaw(obj, ["allowance_percent", "allowance_consumption", "allowance", "percent_consumed", "allowance_equivalence"]);
      if (raw === undefined) continue;
      if (typeof raw === "number") return esc(usageFmtPercent(raw));
      if (typeof raw === "string") return esc(raw);
      if (typeof raw === "object" && !Array.isArray(raw)) {
        const pct = usagePickNumber(raw, ["percent_consumed", "percent", "used_percent"]);
        const listVal = usagePickRaw(raw, ["equivalent_list_value", "estimated_list_value", "list_value", "estimated_cost", "cost"]);
        const bits = [];
        if (pct !== null) bits.push(esc(usageFmtPercent(pct)));
        if (listVal !== undefined) bits.push(usageMoneyHtml(listVal));
        if (raw.window) bits.unshift(esc(String(raw.window)));
        if (bits.length) return bits.join(" · ");
      }
    }
    return "—";
  }

  function usageOutcomesCell(m) {
    if (!m.hasOutcomes) return "—";
    const parts = [];
    if (m.completed !== null) parts.push(esc(fmtNum(m.completed)) + " completed");
    if (m.failed !== null) parts.push(esc(fmtNum(m.failed)) + " failed");
    if (!parts.length) return "—";
    return parts.join(" · ");
  }

  function usageInferredCell(raw, kind) {
    if (raw === null || raw === undefined) return "—";
    let val;
    if (kind === "money") {
      if (typeof raw === "number" || typeof raw === "string") {
        const n = Number(raw);
        val = isFinite(n) ? usageFmtAmount(n) : esc(String(raw));
      } else {
        val = usageMoneyHtml(raw);
      }
    } else {
      if (typeof raw === "number" || typeof raw === "string") {
        const n = Number(raw);
        val = isFinite(n) ? usageFmtAmount(n) : esc(String(raw));
      } else {
        val = esc(String(raw));
      }
    }
    if (val === "—") return "—";
    return '<span class="usage-inferred-val">&#126; ' + val + '</span><span class="tag-inferred" title="Inferred metric (derived, not a measured fact)">inferred</span>';
  }

  function usageComparison(data) {
    if (!data || typeof data !== "object") return null;
    const cands = [
      data.comparison,
      data.compare,
      data.go_vs_openrouter,
      data.go_vs_openrouter_comparison,
      data.facts && data.facts.comparison,
      data.totals && data.totals.comparison
    ];
    for (let i = 0; i < cands.length; i++) {
      if (cands[i] && typeof cands[i] === "object" && !Array.isArray(cands[i])) return cands[i];
    }
    return null;
  }

  function usageIntegrationRows(data) {
    if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
    if (!data || typeof data !== "object") return [];
    const keys = ["integrations", "records", "compatibilities", "adapters", "items", "data"];
    for (let i = 0; i < keys.length; i++) {
      if (Array.isArray(data[keys[i]])) return data[keys[i]];
    }
    return [];
  }

  function usageCompatCell(v) {
    if (v === null || v === undefined || v === "") return "—";
    if (Array.isArray(v)) {
      const items = v.map(function (x) {
        if (x && typeof x === "object") return usageHumanize(usagePickRaw(x, ["label", "name", "method", "value", "id"]) || "");
        return usageHumanize(x);
      }).filter(Boolean);
      return items.length ? esc(items.join(", ")) : "—";
    }
    if (typeof v === "object") {
      const parts = [];
      Object.keys(v).forEach(function (k) {
        const st = v[k];
        if (st === null || st === undefined || st === "") return;
        if (typeof st === "boolean") {
          if (st) parts.push(usageHumanize(k));
          return;
        }
        parts.push(usageHumanize(k) + " (" + usageHumanize(st) + ")");
      });
      return parts.length ? esc(parts.join(", ")) : "—";
    }
    if (typeof v === "boolean") return v ? badge("Yes", "ok") : badge("No", "muted");
    return esc(usageHumanize(v) || String(v));
  }

  function usageCompatBoolCell(v) {
    if (v === null || v === undefined || v === "") return "—";
    if (typeof v === "boolean") return v ? badge("Yes", "ok") : badge("No", "muted");
    const s = String(v).trim().toLowerCase();
    if (s === "true" || s === "yes" || s === "supported" || s === "full") return badge("Yes", "ok");
    if (s === "false" || s === "no" || s === "none" || s === "unsupported") return badge("No", "muted");
    if (s === "partial" || s === "partially supported" || s === "partial support" || s === "limited") return badge("Partial", "warn");
    return usageCompatCell(v);
  }

  function usageCompatStatusKind(status) {
    const s = String(status === undefined || status === null ? "" : status).trim().toLowerCase();
    if (s === "supported") return "ok";
    if (s === "experimental") return "info";
    if (s === "researching") return "warn";
    if (s === "deprecated") return "err";
    return "muted";
  }

  function usageDocsCell(v) {
    const list = [];
    function add(it) {
      if (it === null || it === undefined || it === "") return;
      if (typeof it === "string") {
        list.push({ label: it, url: it });
        return;
      }
      if (typeof it === "object") {
        const url = it.url || it.href || it.link || "";
        const label = it.label || it.title || it.name || url;
        if (label || url) list.push({ label: label || url, url: url || "" });
      }
    }
    if (Array.isArray(v)) v.forEach(add);
    else if (typeof v === "object") add(v);
    else add(v);
    if (!list.length) return "—";
    return list.map(function (l) {
      const url = String(l.url || "");
      const label = esc(l.label || url || "docs");
      if (!/^(https?:\/\/|\/)/i.test(url)) return label;
      return '<a class="usage-docs-link" href="' + esc(url) + '" target="_blank" rel="noopener">' + label + "</a>";
    }).join(", ");
  }

  // ---- Usage tab: renderers ------------------------------------------------

  function usageStatCard(label, valueHtml, subHtml) {
    return (
      '<div class="stat"><div class="label">' + esc(label) + '</div>' +
      '<div class="value value-sm">' + valueHtml + "</div>" +
      (subHtml ? '<div class="stat-sub">' + subHtml + "</div>" : "") +
      "</div>"
    );
  }

  function usageSummaryHtml(data) {
    const m = usageMetrics(data);
    let sub = "";
    if (m.inputTokens !== null || m.outputTokens !== null) {
      sub = "in " + esc(usageCount(m.inputTokens)) + " · out " + esc(usageCount(m.outputTokens));
    }
    const cards = [
      usageStatCard("Total Tokens", esc(usageCount(m.totalTokens)), sub),
      usageStatCard("Input/Output Ratio", esc(usageFmtRatio(m.ioRatio)), "input / output"),
      usageStatCard("Cache Hit Rate", esc(usageFmtCacheRate(m.cacheHitRate)),
        m.cacheRead !== null ? "cache read " + esc(usageCount(m.cacheRead)) : ""),
      usageStatCard("Requests", esc(usageCount(m.requests)), ""),
      usageStatCard("Actual Spend", usageMoneyHtml(m.actualSpend), "per currency · never mixed"),
      usageStatCard("Estimated Spend", usageMoneyHtml(m.estimatedSpend), "list-price equivalent · not spend"),
      usageStatCard("Allowance Consumption", usageAllowanceSummaryHtml(), "latest windows")
    ];
    let html = '<div class="cards">' + cards.join("") + "</div>";
    if (!m.hasOutcomes) {
      html += '<p class="usage-note">Task outcomes are not recorded for this range, so cost/task and requests/task are omitted rather than inferred.</p>';
    }
    return html;
  }

  function usageReportsHtml() {
    if (usageState.reportsError) {
      return usageRetryNotice(usageState.reportsError, "Usage reports");
    }
    const rows = usageReportRows(usageState.reports);
    if (!rows.length) {
      return '<p class="empty">No report rows for this dimension and period yet.</p>';
    }
    const bodyRows = rows.map(function (row) {
      const m = usageMetrics(row);
      const tokensCell =
        esc(usageCount(m.inputTokens)) + " / " + esc(usageCount(m.outputTokens)) +
        (m.totalTokens !== null ? '<div class="usage-sub">total ' + esc(usageCount(m.totalTokens)) + "</div>" : "");
      return [
        "<code>" + esc(usageRowKey(row)) + "</code>",
        esc(usageCount(m.requests)),
        tokensCell,
        esc(usageFmtRatio(m.ioRatio)),
        esc(usageFmtCacheRate(m.cacheHitRate)),
        usageMoneyHtml(m.actualSpend),
        usageMoneyHtml(m.estimatedSpend),
        usageAllowanceCell(row),
        usageOutcomesCell(m),
        usageInferredCell(m.costPerTask, "money"),
        usageInferredCell(m.requestsPerTask, "number")
      ];
    });
    return table(
      ["Group", "Requests", "Tokens (in/out)", "I/O ratio", "Cache hit", "Actual spend", "Estimated spend", "Allowance", "Outcomes", "Cost/task", "Requests/task"],
      bodyRows
    );
  }

  function usageAllowancesHtml() {
    let html = "";
    if (usageState.allowancesError) {
      html += usageRetryNotice(usageState.allowancesError, "Usage allowances");
    } else {
      const windows = usageAllowanceWindows(usageState.allowances);
      if (!windows.length) {
        html += '<p class="empty">No allowance data yet (poll OpenCode Go in the API/CLI).</p>';
      } else {
        html += '<div class="allowance-grid">';
        windows.forEach(function (w, idx) {
          const label = usageWindowLabel(w);
          const provider = String(usagePickRaw(w, ["provider_id", "provider", "billing_provider"]) || "opencode-go");
          const pct = usageAllowancePercent(w);
          const pctClamped = pct === null ? 0 : Math.max(0, Math.min(100, pct));
          const barClass = pct === null ? "" : pctClamped >= 95 ? " pct-err" : pctClamped >= 80 ? " pct-warn" : "";
          const status = usagePickRaw(w, ["status", "rate_limit_status"]);
          const rateStatus = usagePickRaw(w, ["rate_limit_status"]);
          const resetRaw = usagePickRaw(w, ["resets_at", "resetsAt", "reset_at", "resets"]);
          const observedRaw = usagePickRaw(w, ["observed_at", "observedAt"]);
          html += '<div class="allowance-card">' +
            '<div class="allowance-head"><span class="allowance-title">' + esc(label) + "</span>" + badge(provider, "muted") + "</div>" +
            '<div class="allowance-percent">' + (pct === null ? "—" : esc(usageFmtPercent(pct))) +
              '<span class="allowance-sub">consumed</span></div>' +
            '<div class="progress" role="progressbar" aria-valuemin="0" aria-valuemax="100" aria-valuenow="' + esc(String(pctClamped)) + '">' +
              '<div class="progress-bar' + barClass + '" style="width:' + esc(String(pctClamped)) + '%"></div></div>' +
            '<div class="allowance-meta"><span>Resets: ' + esc(usageFmtTimestamp(resetRaw)) + "</span>" +
              '<span>' + (status !== undefined ? usageStatusBadge(status) : "") +
              (rateStatus !== undefined && rateStatus !== status ? " " + usageStatusBadge(rateStatus) : "") + "</span></div>" +
            (observedRaw !== undefined ? '<div class="usage-sub">Observed ' + esc(usageFmtTimestamp(observedRaw)) + "</div>" : "") +
            "</div>";
        });
        html += "</div>";
      }
    }

    const charges = usageFixedCharges();
    if (charges.length) {
      const rows = charges.map(function (c) {
        const provider = usagePickRaw(c, ["provider_id", "provider", "billing_provider"]) || "—";
        const kind = usagePickRaw(c, ["charge_kind", "kind", "label"]) || "—";
        const periodRaw = usagePickRaw(c, ["period_start", "start"]);
        const periodEnd = usagePickRaw(c, ["period_end", "end"]);
        const period = periodRaw !== undefined
          ? esc(String(periodRaw)) + (periodEnd !== undefined ? " – " + esc(String(periodEnd)) : "")
          : esc(usagePickRaw(c, ["period", "billing_period"]) || "—");
        let money;
        if (c.amount_nanos !== undefined || c.nanos !== undefined) {
          money = usageMoneyHtml([{ currency: c.currency || "unspecified", nanos: c.amount_nanos !== undefined ? c.amount_nanos : c.nanos }]);
        } else {
          money = usageMoneyHtml([{ currency: c.currency || c.currency_code || "unspecified", amount: c.amount !== undefined ? c.amount : c.value }]);
        }
        return [
          esc(String(provider)),
          period,
          esc(usageTitleCase(usageHumanize(kind))),
          money,
          esc(String(usagePickRaw(c, ["source", "note"]) || "—"))
        ];
      });
      html += '<div class="card-head" style="margin-top:16px"><h3>Subscription fixed charges</h3>' +
        '<span class="row-status">Recurring plan charges, recorded separately from per-request events</span></div>' +
        table(["Provider", "Period", "Kind", "Amount", "Source"], rows);
    }
    return html;
  }

  function usageComparisonHtml(cmp) {
    if (!cmp) {
      return '<p class="empty">No Go-vs-OpenRouter comparison data yet. It appears once the API reports a `comparison` object from subscription-allowance (OpenCode Go) and pay-as-you-go (OpenRouter) usage.</p>';
    }
    const sides = usageAsObj(cmp.sides);
    const go = usageAsObj(usagePickRaw(cmp, ["opencode_go", "go", "subscription"]) !== undefined
      ? usagePickRaw(cmp, ["opencode_go", "go", "subscription"])
      : usagePickRaw(sides, ["opencode_go", "go", "subscription"]));
    const or = usageAsObj(usagePickRaw(cmp, ["openrouter", "payg", "openrouter_payg"]) !== undefined
      ? usagePickRaw(cmp, ["openrouter", "payg", "openrouter_payg"])
      : usagePickRaw(sides, ["openrouter", "payg", "openrouter_payg"]));
    const comb = usageAsObj(usagePickRaw(cmp, ["combined", "total"]) !== undefined
      ? usagePickRaw(cmp, ["combined", "total"])
      : usagePickRaw(sides, ["combined", "total"]));

    const goRequests = usagePickNumber(go, ["requests", "request_count"]);
    const goAllowanceRaw = usagePickRaw(go, ["allowance_percent", "percent_consumed", "allowance_consumed", "allowance_consumption", "percent"]);
    let goAllowance = "—";
    if (typeof goAllowanceRaw === "number" || typeof goAllowanceRaw === "string") {
      const n = Number(goAllowanceRaw);
      goAllowance = isFinite(n) ? esc(usageFmtPercent(n)) : esc(String(goAllowanceRaw));
    } else if (goAllowanceRaw && typeof goAllowanceRaw === "object") {
      const pct = usagePickNumber(goAllowanceRaw, ["percent_consumed", "percent", "used_percent"]);
      if (pct !== null) goAllowance = esc(usageFmtPercent(pct));
      else goAllowance = usageMoneyHtml(goAllowanceRaw);
    }
    const goEquiv = usageMoneyHtml(usagePickMoney(go, ["equivalent_list_value", "estimated_list_value", "allowance_cost_equiv", "list_value", "equivalent_value", "estimated_spend"]));
    const goFixed = usageMoneyHtml(usagePickMoney(go, ["fixed_charges", "fixed_charge", "fixed", "fixed_cost"]));

    const orRequests = usagePickNumber(or, ["requests", "request_count"]);
    const orActual = usageMoneyHtml(usagePickMoney(or, ["actual_spend", "actual_cost", "spend", "actual", "actual_cost_nanos"]));

    const combRequests = usagePickNumber(comb, ["requests", "request_count"]);
    const combFixed = usageMoneyHtml(usagePickMoney(comb, ["fixed_charges", "fixed_charge", "fixed", "fixed_cost"]));
    const combActual = usageMoneyHtml(usagePickMoney(comb, ["actual_spend", "actual_cost", "actual", "actual_cost_nanos"]));
    const combTotal = usageMoneyHtml(usagePickMoney(comb, ["total_spend", "total", "actual_plus_fixed", "combined_total"]));

    const rows = [
      ["Requests", esc(usageCount(goRequests)), esc(usageCount(orRequests)), esc(usageCount(combRequests))],
      ["Allowance consumed", goAllowance, "—", "—"],
      ["Equivalent list value <span class=\"tag-inferred\">inferred</span>", goEquiv, "—", "—"],
      ["Fixed charge", goFixed, "—", combFixed],
      ["Actual spend", "—", orActual, combActual],
      ['Total spend <span class="usage-sub" style="display:inline">(actual + fixed; estimates excluded)</span>', "—", "—", combTotal]
    ];

    let html =
      '<div class="table-scroll"><table><thead><tr>' +
      "<th>Metric</th><th>OpenCode Go (subscription)</th><th>OpenRouter (PAYG)</th><th>Combined</th>" +
      "</tr></thead><tbody>" +
      rows.map(function (r) {
        return "<tr><td>" + r[0] + "</td><td>" + r[1] + "</td><td>" + r[2] + "</td><td>" + r[3] + "</td></tr>";
      }).join("") +
      "</tbody></table></div>";

    html += '<p class="usage-note"><strong>No double count:</strong> each request belongs to exactly one billing side (Go allowance or OpenRouter PAYG). ' +
      "Combined total spend is actual pay-as-you-go spend + subscription fixed charges per currency; estimates and allowance-equivalent list value are excluded and never mixed across currencies.</p>";

    let warningRaw = usagePickRaw(cmp, ["mixed_usage_warning", "warning"]);
    if (warningRaw === undefined) {
      const mixed = cmp.mixed_usage;
      if (typeof mixed === "string") warningRaw = mixed;
      else if (mixed && typeof mixed === "object") {
        warningRaw = usagePickRaw(mixed, ["warning", "message", "note"]) || (mixed.flagged === true || mixed.present === true || mixed.detected === true ? true : undefined);
      }
    }
    let warning = "";
    if (warningRaw === true) {
      warning = "Mixed usage detected: the same session contains both Go allowance and OpenRouter PAYG requests; they are kept separate, never summed into one cost.";
    } else if (typeof warningRaw === "string") {
      warning = warningRaw;
    }
    if (warning) {
      html += '<div class="notice notice-warn">' + esc(warning) + "</div>";
    }
    return html;
  }

  function usageIntegrationsHtml() {
    if (usageState.integrationsError) {
      return usageRetryNotice(usageState.integrationsError, "Usage integrations");
    }
    const rows = usageIntegrationRows(usageState.integrations);
    if (!rows.length) {
      return '<p class="empty">No integration compatibility records yet.</p>';
    }
    const bodyRows = rows.map(function (r) {
      const agent = usagePickRaw(r, ["agent", "agent_id", "display_name", "name", "id"]) || "—";
      const vendor = usagePickRaw(r, ["vendor", "agent_vendor", "company"]) || "—";
      const method = usagePickRaw(r, ["method", "integration_methods", "methods"]);
      const os = usagePickRaw(r, ["os", "supported_os", "operating_systems"]);
      const versions = usagePickRaw(r, ["versions", "supported_versions", "agent_versions"]);
      const telemetry = usagePickRaw(r, ["telemetry_fields", "capabilities", "capability_summary"]);
      const subagent = usagePickRaw(r, ["subagent", "subagent_support", "subagents"]);
      const providerFlex = usagePickRaw(r, ["provider_flexibility", "provider_independence", "provider_flexible"]);
      const localModels = usagePickRaw(r, ["local_models", "local_model_support", "supports_local_models"]);
      const status = usagePickRaw(r, ["status", "integration_status"]) || "Planned";
      const lastVerified = usagePickRaw(r, ["last_verified", "last_verified_at", "verified_at"]);
      const docs = usagePickRaw(r, ["docs", "docs_links", "documentation", "links"]);
      return [
        "<code>" + esc(String(agent)) + "</code>",
        esc(String(vendor)),
        usageCompatCell(method),
        usageCompatCell(os),
        usageCompatCell(versions),
        usageCompatCell(telemetry),
        usageCompatBoolCell(subagent),
        usageCompatBoolCell(providerFlex),
        usageCompatBoolCell(localModels),
        '<span class="compat-status-cell">' + badge(usageTitleCase(String(status)), usageCompatStatusKind(status)) + "</span>",
        esc(usageFmtTimestamp(lastVerified)),
        usageDocsCell(docs)
      ];
    });
    return table(
      ["Agent", "Vendor", "Method", "OS", "Versions", "Telemetry fields", "Subagent", "Provider flexibility", "Local models", "Status", "Last verified", "Docs"],
      bodyRows
    );
  }

  function usageFilterSelect(id, label, options, current) {
    return (
      '<div class="field"><label for="' + esc(id) + '">' + esc(label) + "</label>" +
      '<select id="' + esc(id) + '" class="settings-input" aria-label="' + esc(label) + '">' +
      options.map(function (o) {
        return '<option value="' + esc(o.value) + '"' + (o.value === current ? " selected" : "") + ">" + esc(o.label) + "</option>";
      }).join("") +
      "</select></div>"
    );
  }

  function renderUsage() {
    let html = pageHeader(
      "Usage",
      "Usage ledger, reports, allowance consumption, and provider economics",
      '<button id="usage-refresh-btn" class="btn btn-sm"' + (usageState.loading ? " disabled" : "") + ">" +
        (usageState.loading ? "Refreshing…" : "Refresh") + "</button>"
    );

    // Summary
    html += '<div class="card"><div class="card-head"><h3>Summary</h3>' +
      '<span class="row-status">Recorded facts · per-currency maps are never mixed</span></div>';
    if (usageState.summaryError) {
      html += usageRetryNotice(usageState.summaryError, "Usage telemetry");
    } else if (!usageState.summary) {
      html += '<p class="empty">No summary data yet.</p>';
    } else {
      html += usageSummaryHtml(usageState.summary);
    }
    html += "</div>";

    // Reports
    html += '<div class="card"><div class="card-head"><h3>Reports</h3>' +
      '<span class="row-status">' + (usageState.reportsLoading ? "Loading…" : "Facts vs inferred · inferred metrics are tagged") + "</span></div>" +
      '<div class="row usage-filters">' +
      usageFilterSelect("usage-dimension", "Dimension", USAGE_DIMENSIONS, usageState.dimension) +
      usageFilterSelect("usage-period", "Period", USAGE_PERIODS, usageState.period) +
      '<div class="field"><label for="usage-from">From</label>' +
        '<input id="usage-from" class="settings-input" type="date" aria-label="From date" value="' + esc(usageState.from) + '"></div>' +
      '<div class="field"><label for="usage-to">To</label>' +
        '<input id="usage-to" class="settings-input" type="date" aria-label="To date" value="' + esc(usageState.to) + '"></div>' +
      "</div>" +
      '<div class="usage-reports-body">' + usageReportsHtml() + "</div></div>";

    // Allowances & fixed charges
    html += '<div class="card"><div class="card-head"><h3>Allowances &amp; fixed charges</h3>' +
      '<span class="row-status">Subscription allowance windows and recurring plan charges</span></div>' +
      usageAllowancesHtml() + "</div>";

    // Go vs OpenRouter comparison (comparison read from summary or reports).
    const cmp = usageComparison(usageState.summary) || usageComparison(usageState.reports);
    html += '<div class="card"><div class="card-head"><h3>OpenCode Go vs OpenRouter</h3>' +
      '<span class="row-status">Subscription allowance vs pay-as-you-go economics</span></div>' +
      usageComparisonHtml(cmp) + "</div>";

    // OpenRouter integration panel (optional; defensive against missing routes)
    html += '<div id="openrouter-panel" class="or-panel">' + orPanelHtml() + "</div>";

    // Compatibility / integrations
    html += '<div class="card"><div class="card-head"><h3>Compatibility &amp; integrations</h3>' +
      '<span class="row-status">Agent adapter capability and telemetry coverage</span></div>' +
      usageIntegrationsHtml() + "</div>";

    setHtml(html);

    const refreshBtn = document.getElementById("usage-refresh-btn");
    if (refreshBtn) {
      refreshBtn.addEventListener("click", function () {
        if (usageState.loading) return;
        showUsage();
      });
    }
    view.querySelectorAll('[data-usage-retry="all"]').forEach(function (btn) {
      btn.addEventListener("click", function () {
        showUsage();
      });
    });
    const dimSelect = document.getElementById("usage-dimension");
    if (dimSelect) {
      dimSelect.addEventListener("change", function () {
        usageState.dimension = dimSelect.value || "overall";
        refreshUsageReports();
      });
    }
    const periodSelect = document.getElementById("usage-period");
    if (periodSelect) {
      periodSelect.addEventListener("change", function () {
        usageState.period = periodSelect.value || "daily";
        refreshUsageReports();
      });
    }
    const fromInput = document.getElementById("usage-from");
    if (fromInput) {
      fromInput.addEventListener("change", function () {
        usageState.from = fromInput.value || "";
        refreshUsageReports();
      });
    }
    const toInput = document.getElementById("usage-to");
    if (toInput) {
      toInput.addEventListener("change", function () {
        usageState.to = toInput.value || "";
        refreshUsageReports();
      });
    }
    wireOpenRouterPanel();
  }

  // ---- OpenRouter integration panel (Usage tab + Settings) -----------------
  //
  // Planned API contracts (all read-only GETs; mutations require confirm:true).
  // The OpenRouter routes are not enabled in every build: every request below
  // is defensive and renders a graceful "not available in this build yet"
  // notice on 404/405/501. Raw API keys are never accepted or rendered — only
  // SecretRef strings (environment:NAME / keychain:path / store:key). Money is
  // always rendered per currency with currency badges; missing values are `—`.
  //
  //   GET    /api/v1/usage/openrouter/status
  //     -> { configured, secret_ref|credential_ref, kind|auth_kind,
  //          auth_status|status: Ok|Connected|Configured|Missing|Expired|
  //            Unauthorized|InsufficientScope|Revoked|Unavailable,
  //          scopes|capabilities, last_checked|last_verified_at, rotated_at,
  //          revoked_at, last_error }
  //     (fallback on 404/405: GET /connection)
  //   PUT    /api/v1/usage/openrouter/connection  {secret_ref, kind, confirm:true}
  //     (fallback on 404/405: POST /connect with the same body)
  //   POST   /api/v1/usage/openrouter/rotate      {secret_ref, kind, confirm:true}
  //     (fallback on 404/405: PUT /connection with rotate:true)
  //   DELETE /api/v1/usage/openrouter/connection  {confirm:true}
  //     (fallback on 404/405: POST /revoke {confirm:true})
  //   POST   /api/v1/usage/openrouter/activity/sync
  //     {from?, to?, confirm:true}
  //     -> { imported|imported_rows|rows_imported|inserted,
  //          duplicates|duplicates_skipped|deduplicated,
  //          date_range|range, status|result,
  //          outside_window|outside_api_window }
  //   GET    /api/v1/usage/openrouter/activity[?from=&to=]
  //     -> { rows|aggregates|items|activity: [{ activity_date|date, model,
  //          provider_name|provider, requests, prompt_tokens, completion_tokens,
  //          reasoning_tokens, cached_tokens, usage|usage_nanos,
  //          byok_usage_inference|byok_usage_inference_nanos, currency }] }
  //   GET    /api/v1/usage/openrouter/generation?id=<gen-id>
  //     -> { generation: { id|generation_id, model|model_permaslug,
  //          provider_name|upstream_provider, created_at|timestamp,
  //          native_tokens_prompt|prompt_tokens,
  //          native_tokens_completion|completion_tokens,
  //          native_tokens_cached|cached_tokens,
  //          native_tokens_reasoning|reasoning_tokens,
  //          total_cost|usage, upstream_inference_cost, is_byok,
  //          cache_discount, latency|latency_ms, generation_time,
  //          moderation_latency, ttft, finish_reason,
  //          provider_responses: [{ provider_name|provider, status,
  //            latency|latency_ms, is_byok, finish_reason }] } }
  //     (or the generation object directly at the top level)
  //   GET    /api/v1/usage/openrouter/credits
  //     -> { snapshots: [...], latest: { observed_at|captured_at,
  //          total_credits|total_credits_nanos, total_usage|total_usage_nanos,
  //          remaining_credit|remaining_balance|remaining_credit_nanos,
  //          grant_credits, grant_usage, currency } }
  //   GET    /api/v1/usage/openrouter/purchases
  //     -> { purchases|rows|items: [{ purchased_at|date,
  //          credit_amount_nanos|credit_amount_usd|credit_amount,
  //          platform_fee_nanos|platform_fee_usd|platform_fee,
  //          total_charged_nanos|total_charged_usd|total_charged, currency,
  //          source, external_id, notes }] }
  //   POST   /api/v1/usage/openrouter/purchases
  //     { confirm:true, purchased_at:"YYYY-MM-DD", credit_amount_nanos,
  //       platform_fee_nanos?, total_charged_nanos?, currency, source,
  //       external_id?, notes? }
  //   GET    /api/v1/usage/openrouter/reconcile[?from=&to=]
  //     -> ReconciliationReport { range, activity:{usage, coverage_window,...},
  //          generations:{recorded_cost,...}, credits:{total_usage|consumed,
  //          remaining_credit,...}, analytics:{...}, purchases:{total_charged,
  //          platform_fee,...}, key_counters, currency_totals:{...},
  //          discrepancies:[{ kind, amount, currency, evidence }] }
  //     (also accepts an explicit currency comparison list/map in
  //      currency_comparison|comparison|currency_rows|currencies|by_currency)
  //
  // Not implemented here by design (no documented route / no OpenRouter API):
  // generation-content fetching, OpenRouter-side purchase creation, automatic
  // background scheduling, and a separate generation enrich mutation.

  const OPENROUTER_BASE = "/api/v1/usage/openrouter";

  const openRouterState = {
    loaded: false,
    loading: false,
    requestId: 0,
    connection: null,
    connectionError: null,
    credits: null,
    creditsError: null,
    purchases: null,
    purchasesError: null,
    reconcile: null,
    reconcileError: null,
    reconcileLoading: false,
    reconcileFrom: "",
    reconcileTo: "",
    activity: null,
    activityError: null,
    importFrom: "",
    importTo: "",
    syncLoading: false,
    syncError: null,
    syncResult: null,
    syncRequestId: 0,
    generationId: "",
    generationLoading: false,
    generationData: null,
    generationError: null
  };

  const OR_METRIC_DEFS = [
    { id: "activity", keys: ["activity_spend", "activity", "activity_usage", "activity_cost", "activity_total"] },
    { id: "generation", keys: ["generation_cost", "generations", "generation_recorded_cost", "recorded_cost", "generation_total"] },
    { id: "credits", keys: ["credits_consumed", "credits", "credits_usage", "credits_total"] },
    { id: "byok_estimated", keys: ["byok_estimated", "byok_estimate", "estimated_upstream", "estimated_upstream_cost"] },
    { id: "byok_actual", keys: ["byok_actual", "byok_actual_cost", "actual_upstream", "upstream_actual", "upstream_inference_cost"] },
    { id: "purchase_fees", keys: ["purchase_fees", "platform_fees", "platform_fee"] },
    { id: "purchases_charged", keys: ["purchases_total_charged", "total_charged", "purchases_charged"] },
    { id: "remaining", keys: ["remaining_balance", "remaining_credit", "remaining"] },
    { id: "total_spend", keys: ["total_spend", "total"] }
  ];

  function orUnavailable(err) {
    return !!(err && (err.status === 404 || err.status === 405 || err.status === 501));
  }

  function orFirstKeyRaw(obj, keys) {
    if (!obj || typeof obj !== "object") return null;
    for (let i = 0; i < (keys || []).length; i++) {
      const k = keys[i];
      const v = obj[k];
      if (v !== undefined && v !== null && v !== "") return { key: k, raw: v };
    }
    return null;
  }

  function orMapHtml(map) {
    const keys = map && typeof map === "object" ? Object.keys(map).sort() : [];
    if (!keys.length) return "—";
    return '<span class="currency-list">' + keys.map(function (c) {
      return '<span class="currency-badge">' + esc(c) + " " + esc(usageFmtAmount(map[c])) + "</span>";
    }).join(" ") + "</span>";
  }

  function orMoneyToMap(raw, key, defaultCurrency) {
    const out = {};
    const defCur = usageCurrencyLabel(defaultCurrency || "unspecified");
    if (raw === null || raw === undefined || raw === "") return out;
    if (typeof raw === "number" || typeof raw === "string") {
      const n = Number(raw);
      if (!isFinite(n)) return out;
      const amt = key && /nanos/i.test(String(key)) ? n / 1e9 : n;
      out[defCur] = amt;
      return out;
    }
    if (Array.isArray(raw)) {
      raw.forEach(function (it) {
        if (!it || typeof it !== "object") return;
        let amt = null;
        if (it.nanos !== undefined) amt = Number(it.nanos) / 1e9;
        else if (it.amount_nanos !== undefined) amt = Number(it.amount_nanos) / 1e9;
        else if (it.amount !== undefined) amt = Number(it.amount);
        else if (it.value !== undefined) amt = Number(it.value);
        if (amt === null || !isFinite(amt)) return;
        const cur = usageCurrencyLabel(it.currency || defCur);
        out[cur] = (out[cur] || 0) + amt;
      });
      return out;
    }
    if (typeof raw === "object") {
      if (raw.by_currency && typeof raw.by_currency === "object") {
        return orMoneyToMap(raw.by_currency, "", defCur);
      }
      const hasAmt = raw.nanos !== undefined || raw.amount_nanos !== undefined || raw.amount !== undefined || raw.value !== undefined;
      if (hasAmt) {
        let amt = null;
        if (raw.nanos !== undefined) amt = Number(raw.nanos) / 1e9;
        else if (raw.amount_nanos !== undefined) amt = Number(raw.amount_nanos) / 1e9;
        else amt = Number(raw.amount !== undefined ? raw.amount : raw.value);
        if (!isFinite(amt)) return out;
        const cur = usageCurrencyLabel(raw.currency !== undefined ? raw.currency : defCur);
        out[cur] = amt;
        return out;
      }
      // Currency map { USD: 0.12, EUR: { nanos: ... } }.
      Object.keys(raw).forEach(function (k) {
        if (["nanos", "amount", "value", "amount_nanos", "by_currency", "currency"].indexOf(k) !== -1) return;
        const sub = orMoneyToMap(raw[k], key, k);
        Object.keys(sub).forEach(function (c) {
          out[c] = (out[c] || 0) + sub[c];
        });
      });
      return out;
    }
    return out;
  }

  function orMapAdd(a, b) {
    const out = {};
    [a || {}, b || {}].forEach(function (m) {
      Object.keys(m).forEach(function (c) {
        const n = Number(m[c]);
        if (!isFinite(n)) return;
        out[c] = (out[c] || 0) + n;
      });
    });
    return out;
  }

  function orRowMoney(row, keys, defaultCurrency) {
    if (!row || typeof row !== "object") return "—";
    const hit = orFirstKeyRaw(row, keys);
    if (!hit) return "—";
    const def = row.currency || row.currency_code || defaultCurrency || "unspecified";
    return orMapHtml(orMoneyToMap(hit.raw, hit.key, def));
  }

  function orNumText(v) {
    if (v === null || v === undefined || v === "") return "—";
    if (typeof v === "number" && isFinite(v)) return esc(String(v));
    const n = Number(v);
    if (isFinite(n)) return esc(String(n));
    return esc(String(v));
  }

  function orMs(v) {
    if (v === null || v === undefined || v === "") return "—";
    const n = Number(v);
    if (!isFinite(n)) return esc(String(v));
    return esc(String(Math.round(n * 10) / 10)) + " ms";
  }

  function orDateText(v) {
    if (v === null || v === undefined || v === "") return "—";
    const s = String(v).trim();
    if (/^\d{4}-\d{2}-\d{2}$/.test(s)) return esc(s);
    return esc(usageFmtTimestamp(v));
  }

  function orValueText(v) {
    if (v === undefined || v === null || v === "") return "—";
    if (Array.isArray(v)) return esc(v.map(function (x) { return String(x); }).join(", "));
    if (typeof v === "object") {
      const r = orRangeText(v);
      if (r) return esc(r);
      try {
        const s = JSON.stringify(v);
        return esc(s.length > 300 ? s.slice(0, 297) + "…" : s);
      } catch (_) { return "—"; }
    }
    return esc(String(v));
  }

  function orRangeText(value) {
    if (!value) return "";
    if (typeof value === "string") return value;
    if (Array.isArray(value)) return value.map(function (x) { return String(x); }).join(", ");
    if (typeof value === "object") {
      const from = usagePickRaw(value, ["from", "start", "start_date", "first"]);
      const to = usagePickRaw(value, ["to", "end", "end_date", "last"]);
      if (from !== undefined || to !== undefined) {
        return String(from === undefined ? "?" : from) + " → " + String(to === undefined ? "?" : to);
      }
    }
    return "";
  }

  function orNotice(err, label) {
    const missing = orUnavailable(err) || !!(err && /not available in this build yet/i.test(String(err.message || "")));
    if (missing) {
      return '<div class="notice notice-info usage-notice">' + esc(label) +
        " — OpenRouter integration is not available in this build yet.</div>";
    }
    return '<div class="notice notice-err usage-notice">Could not load ' + esc(label) + ": " +
      errHtml(err) + ' <button type="button" class="btn btn-sm" data-or-action="refresh-all">Retry</button></div>';
  }

  function orKvList(rows) {
    const body = (rows || []).map(function (r) {
      if (!r) return "";
      return '<div class="or-kv-row"><div class="or-kv-label">' + esc(r[0]) +
        '</div><div class="or-kv-value">' + r[1] + "</div></div>";
    }).join("");
    return '<div class="inset-group or-kv">' + body + "</div>";
  }

  function orScopeCell(scopes) {
    if (Array.isArray(scopes)) {
      if (!scopes.length) return "—";
      return scopes.map(function (s) {
        return '<span class="currency-badge">' + esc(String(s)) + "</span>";
      }).join(" ");
    }
    if (typeof scopes === "string" && scopes.trim()) {
      return '<span class="currency-badge">' + esc(scopes.trim()) + "</span>";
    }
    if (scopes && typeof scopes === "object") {
      const keys = Object.keys(scopes).filter(function (k) { return scopes[k]; });
      if (!keys.length) return "—";
      return keys.map(function (k) {
        return '<span class="currency-badge">' + esc(String(k)) + "</span>";
      }).join(" ");
    }
    return "—";
  }

  function orConnectionInfo(conn) {
    let src = conn && typeof conn === "object" ? conn : {};
    if (src.connection && typeof src.connection === "object") src = src.connection;
    const rawStatus = String(usagePickRaw(src, ["auth_status", "status", "state", "health", "auth"]) || "").toLowerCase();
    const ref = usagePickRaw(src, ["secret_ref", "credential_ref", "credential_reference", "ref"]);
    const configured = src.configured === true || !!ref;
    const revoked = src.revoked === true || !!usagePickRaw(src, ["revoked_at"]);
    let label = "Not connected";
    let kind = "muted";
    if (revoked || /revok/.test(rawStatus)) { label = "Revoked"; kind = "muted"; }
    else if (/insufficient|scope|forbidden|403/.test(rawStatus)) { label = "Insufficient scope"; kind = "err"; }
    else if (/unauth|invalid|denied|401/.test(rawStatus)) { label = "Unauthorized"; kind = "err"; }
    else if (/expired/.test(rawStatus)) { label = "Expired"; kind = "warn"; }
    else if (/missing/.test(rawStatus)) { label = "Missing key"; kind = "warn"; }
    else if (rawStatus === "ok" || /^(connected|valid|active|ready|healthy)/.test(rawStatus)) { label = "Connected"; kind = "ok"; }
    else if (/config|pending|unverified|not_verified/.test(rawStatus) || (configured && !rawStatus)) { label = "Configured"; kind = "info"; }
    else if (/unavailable|error|fail/.test(rawStatus)) { label = "Unavailable"; kind = "err"; }
    else if (configured) { label = "Configured"; kind = "info"; }
    return {
      label: label,
      kind: kind,
      configured: configured,
      revoked: revoked,
      ref: ref,
      keyKind: usagePickRaw(src, ["kind", "auth_kind", "key_kind", "credential_kind"]),
      scopes: usagePickRaw(src, ["scopes", "scope", "capabilities"]),
      lastChecked: usagePickRaw(src, ["last_checked", "last_verified_at", "verified_at", "checked_at"]),
      rotatedAt: usagePickRaw(src, ["rotated_at"]),
      lastError: usagePickRaw(src, ["last_error", "error"])
    };
  }

  async function orFetchStatus() {
    try {
      return await api(OPENROUTER_BASE + "/status");
    } catch (err) {
      if (err && (err.status === 404 || err.status === 405)) {
        return await api(OPENROUTER_BASE + "/connection");
      }
      throw err;
    }
  }

  async function orMutation(attempts, body) {
    let lastErr = null;
    for (let i = 0; i < attempts.length; i++) {
      try {
        return await api(attempts[i].path, { method: attempts[i].method, body: body });
      } catch (err) {
        lastErr = err;
        if (!err || (err.status !== 404 && err.status !== 405)) throw err;
      }
    }
    throw lastErr || new Error("OpenRouter connection API is not available in this build yet.");
  }

  function orValidateSecretRef(raw) {
    const s = requireValue(raw, "Secret reference");
    if (!/^(environment|keychain|store|file):[^\s]+$/i.test(s)) {
      throw new Error("Enter a secret reference like environment:OPENROUTER_API_KEY or keychain:umr/openrouter — raw API keys are never accepted in the UI.");
    }
    return s;
  }

  function orActivityUrl() {
    const params = [];
    if (openRouterState.importFrom) params.push("from=" + encodeURIComponent(openRouterState.importFrom));
    if (openRouterState.importTo) params.push("to=" + encodeURIComponent(openRouterState.importTo));
    return OPENROUTER_BASE + "/activity" + (params.length ? "?" + params.join("&") : "");
  }

  function orReconcileUrl() {
    const params = [];
    if (openRouterState.reconcileFrom) params.push("from=" + encodeURIComponent(openRouterState.reconcileFrom));
    if (openRouterState.reconcileTo) params.push("to=" + encodeURIComponent(openRouterState.reconcileTo));
    return OPENROUTER_BASE + "/reconcile" + (params.length ? "?" + params.join("&") : "");
  }

  async function loadOpenRouter(force) {
    if (openRouterState.loading && !force) return;
    const id = ++openRouterState.requestId;
    openRouterState.loading = true;
    renderOpenRouterPanel();

    const results = await Promise.allSettled([
      orFetchStatus(),
      api(OPENROUTER_BASE + "/credits"),
      api(OPENROUTER_BASE + "/purchases"),
      api(orReconcileUrl()),
      api(orActivityUrl())
    ]);
    if (id !== openRouterState.requestId) return;

    const conn = results[0];
    openRouterState.connection = conn.status === "fulfilled" ? (conn.value || null) : null;
    openRouterState.connectionError = conn.status === "rejected" ? conn.reason : null;

    const credits = results[1];
    openRouterState.credits = credits.status === "fulfilled" ? (credits.value || null) : null;
    openRouterState.creditsError = credits.status === "rejected" ? credits.reason : null;

    const purchases = results[2];
    openRouterState.purchases = purchases.status === "fulfilled" ? (purchases.value || null) : null;
    openRouterState.purchasesError = purchases.status === "rejected" ? purchases.reason : null;

    const rec = results[3];
    openRouterState.reconcile = rec.status === "fulfilled" ? (rec.value || null) : null;
    openRouterState.reconcileError = rec.status === "rejected" ? rec.reason : null;

    const act = results[4];
    openRouterState.activity = act.status === "fulfilled" ? (act.value || null) : null;
    openRouterState.activityError = act.status === "rejected" ? act.reason : null;

    openRouterState.loading = false;
    openRouterState.loaded = true;
    renderOpenRouterPanel();
  }

  function renderOpenRouterPanel() {
    if (activeTab !== "usage") return;
    const el = document.getElementById("openrouter-panel");
    if (!el) return;
    el.innerHTML = orPanelHtml();
    wireOpenRouterPanel();
  }

  function orPanelHtml() {
    let html = '<div class="card"><div class="card-head"><h3>OpenRouter</h3>' +
      '<span class="row-status">' + (openRouterState.loading ? "Loading…" : "Optional integration · connection, aggregates, generation lookup, reconciliation") + "</span>" +
      '<button type="button" id="or-refresh-btn" class="btn btn-sm"' + (openRouterState.loading ? " disabled" : "") + ">" +
      (openRouterState.loading ? "Refreshing…" : "Refresh OpenRouter") + "</button></div>" +
      '<p class="usage-note">OpenRouter is optional — UMR works without it. <strong>API keys are stored in UMR secrets; never sent to the frontend.</strong> Only secret reference strings (e.g. <code>environment:OPENROUTER_API_KEY</code>) are shown or entered here.</p></div>';
    html += orConnectionCardHtml();
    html += orImportCardHtml();
    html += orGenerationCardHtml();
    html += orCreditsCardHtml();
    html += orReconciliationCardHtml();
    return html;
  }

  function orConnectionCardHtml() {
    const err = openRouterState.connectionError;
    const unavailable = orUnavailable(err);
    const hasConn = !!openRouterState.connection;
    const info = orConnectionInfo(openRouterState.connection || {});
    let html = '<div class="card"><div class="card-head"><h3>OpenRouter connection</h3>';
    html += '<span class="row-status">' + badge(hasConn ? info.label : (unavailable ? "Not available" : (err ? "Error" : "Not loaded")), hasConn ? info.kind : (unavailable ? "muted" : (err ? "err" : "muted"))) + "</span></div>";
    if (err) html += orNotice(err, "OpenRouter connection status");
    if (hasConn) {
      html += orKvList([
        ["Connection status", badge(info.label, info.kind)],
        ["Credential reference", info.ref ? "<code>" + esc(String(info.ref)) + "</code>" : '<span class="settings-value-empty">—</span>'],
        ["Key kind", info.keyKind ? "<code>" + esc(String(info.keyKind)) + "</code>" : "—"],
        ["Scopes", orScopeCell(info.scopes)],
        ["Last checked", esc(usageFmtTimestamp(info.lastChecked))],
        info.rotatedAt ? ["Rotated at", esc(usageFmtTimestamp(info.rotatedAt))] : null,
        info.lastError ? ["Last error", '<span class="or-error-text">' + esc(String(info.lastError)) + "</span>"] : null
      ]);
    } else if (!err) {
      html += '<p class="state">' + (openRouterState.loading ? "Loading connection status…" : "No connection status loaded yet.") + "</p>";
    }
    html += '<div class="or-actions">' +
      '<button type="button" class="btn btn-primary btn-sm" data-or-action="connect"' + (unavailable ? " disabled" : "") + ">" +
      (hasConn && info.configured && !info.revoked ? "Reconnect…" : "Connect…") + "</button>" +
      '<button type="button" class="btn btn-sm" data-or-action="rotate"' + (unavailable || !hasConn || !info.configured || info.revoked ? " disabled" : "") + ">Rotate…</button>" +
      '<button type="button" class="btn btn-danger btn-sm" data-or-action="revoke"' + (unavailable || !hasConn || !info.configured || info.revoked ? " disabled" : "") + ">Revoke…</button>" +
      "</div>" +
      '<p class="usage-note">Connect stores only a <strong>secret reference</strong> resolved inside UMR secrets (<code>environment:OPENROUTER_API_KEY</code> or <code>keychain:umr/openrouter</code>). Rotate updates the reference and re-validates auth; revoke marks the connection revoked and blocks further OpenRouter calls.</p>' +
      "</div>";
    return html;
  }

  async function refreshOrActivity() {
    try {
      const data = await api(orActivityUrl());
      openRouterState.activity = data || null;
      openRouterState.activityError = null;
    } catch (err) {
      openRouterState.activity = null;
      openRouterState.activityError = err;
    }
    renderOpenRouterPanel();
  }

  function orActivityRows(data) {
    if (!data) return [];
    if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
    const list = usagePickRaw(data, ["rows", "aggregates", "items", "activity", "records"]);
    if (Array.isArray(list)) return list.filter(function (x) { return x && typeof x === "object"; });
    return [];
  }

  function orImportResultHtml() {
    const res = openRouterState.syncResult;
    if (!res) return "";
    const obj = res && typeof res === "object" && !Array.isArray(res) ? res : {};
    const imported = usagePickNumber(obj, ["imported", "imported_rows", "rows_imported", "inserted", "aggregates_imported", "imported_aggregates"]);
    const duplicates = usagePickNumber(obj, ["duplicates", "duplicate_rows", "duplicates_skipped", "deduplicated", "updated"]);
    const outside = usagePickRaw(obj, ["outside_window", "outside_api_window", "outside_window_dates", "outside_window_status"]);
    const status = usagePickRaw(obj, ["status", "result", "state"]);
    const range = usagePickRaw(obj, ["date_range", "range", "dates"]);
    const outsideFlag = outside === true || (Array.isArray(outside) && outside.length > 0) ||
      (outside && typeof outside === "object" && Object.keys(outside).length > 0) ||
      (typeof outside === "string" && outside !== "" && outside.toLowerCase() !== "false" && outside.toLowerCase() !== "none") ||
      (typeof status === "string" && /outside|window/i.test(status));
    const kind = outsideFlag ? "warn" : "ok";
    let html = '<div class="notice notice-' + kind + ' or-sync-result">';
    html += '<div class="or-sync-line">Imported: <strong>' + (imported === null ? "—" : esc(fmtNum(imported))) +
      "</strong> · Duplicates: <strong>" + (duplicates === null ? "—" : esc(fmtNum(duplicates))) + "</strong>" +
      (range !== undefined ? " · Range: <code>" + orValueText(range) + "</code>" : "") +
      (status !== undefined ? " · Status: <code>" + orValueText(status) + "</code>" : "") + "</div>";
    if (outside !== undefined) {
      html += '<div class="or-sync-line">Outside 30-day API window: <strong>' + orValueText(outside) + "</strong>" +
        (outsideFlag ? " — older dates are reported explicitly and no history was fabricated." : "") + "</div>";
    }
    html += '<div class="or-sync-line"><strong>Provider aggregates only — not individual request rows.</strong></div>';
    return html + "</div>";
  }

  function orImportCardHtml() {
    const unavailable = orUnavailable(openRouterState.activityError);
    let html = '<div class="card"><div class="card-head"><h3>OpenRouter historical activity import</h3>' +
      '<span class="row-status">Provider aggregates only — not individual request rows</span></div>';
    html += '<div class="or-toolbar">' +
      '<div class="field"><label for="or-import-from">From (optional)</label>' +
      '<input id="or-import-from" class="settings-input" type="date" value="' + esc(openRouterState.importFrom) + '" aria-label="Import from date"></div>' +
      '<div class="field"><label for="or-import-to">To (optional)</label>' +
      '<input id="or-import-to" class="settings-input" type="date" value="' + esc(openRouterState.importTo) + '" aria-label="Import to date"></div>' +
      '<button type="button" class="btn btn-sm" data-or-action="import-activity"' + (openRouterState.syncLoading || unavailable ? " disabled" : "") + ">" +
      (openRouterState.syncLoading ? "Importing…" : "Import activity…") + "</button>" +
      '<button type="button" class="btn btn-sm" data-or-action="refresh-activity"' + (unavailable ? " disabled" : "") + ">Refresh aggregates</button>" +
      "</div>" +
      '<p class="usage-note">Activity import is bounded by OpenRouter\'s rolling <strong>30 completed UTC days</strong> window. Leave dates blank for the default incremental sync; older ranges are reported as outside the API window (never an empty success). Re-imports are idempotent and rows stay labelled <strong>provider aggregates</strong> (<code>is_aggregate=1</code>) — they are never converted into individual request events.</p>';
    if (openRouterState.syncError) html += orNotice(openRouterState.syncError, "OpenRouter activity import");
    if (openRouterState.syncResult) html += orImportResultHtml();
    html += '<h4 class="or-subhead">Imported activity aggregates</h4>';
    if (openRouterState.activityError) {
      html += orNotice(openRouterState.activityError, "OpenRouter activity aggregates");
    } else {
      const rows = orActivityRows(openRouterState.activity);
      if (!rows.length) {
        html += '<p class="empty">No activity aggregates imported yet.</p>';
      } else {
        const shown = rows.slice(0, 200);
        const body = shown.map(function (r) {
          return [
            orDateText(usagePickRaw(r, ["activity_date", "date", "day"])),
            "<code>" + esc(String(usagePickRaw(r, ["model", "model_permaslug", "model_id"]) || "—")) + "</code>",
            esc(String(usagePickRaw(r, ["provider_name", "provider", "upstream_provider"]) || "—")),
            orNumText(usagePickRaw(r, ["requests", "request_count"])),
            orNumText(usagePickRaw(r, ["prompt_tokens", "min_input_tokens"])),
            orNumText(usagePickRaw(r, ["completion_tokens", "min_output_tokens"])),
            orNumText(usagePickRaw(r, ["reasoning_tokens"])),
            orNumText(usagePickRaw(r, ["cached_tokens", "cache_read_tokens", "cache_tokens"])),
            orRowMoney(r, ["usage_nanos", "usage_usd", "usage", "total_usage_nanos"], "USD"),
            orRowMoney(r, ["byok_usage_inference_nanos", "byok_usage_inference_usd", "byok_usage_inference", "byok_usage"], "USD")
          ];
        });
        html += table(["Date", "Model", "Provider", "Requests", "Prompt", "Completion", "Reasoning", "Cached", "Usage (credits)", "BYOK inference"], body);
        if (rows.length > shown.length) {
          html += '<p class="usage-note">Showing first ' + shown.length + " of " + rows.length + " aggregate rows.";
        }
      }
    }
    return html + "</div>";
  }

  function orGenerationCardHtml() {
    const unavailable = orUnavailable(openRouterState.generationError);
    let html = '<div class="card"><div class="card-head"><h3>OpenRouter generation lookup</h3>' +
      '<span class="row-status">Per-request model, upstream provider, tokens, costs, and fallback attempts</span></div>';
    html += '<div class="or-toolbar">' +
      '<div class="field"><label for="or-gen-id">Generation id</label>' +
      '<input id="or-gen-id" class="settings-input or-gen-input" type="text" placeholder="gen-…" value="' + esc(openRouterState.generationId) + '" aria-label="OpenRouter generation id" autocomplete="off" spellcheck="false"></div>' +
      '<button type="button" class="btn btn-primary btn-sm" data-or-action="lookup-generation"' + (openRouterState.generationLoading || unavailable ? " disabled" : "") + ">" +
      (openRouterState.generationLoading ? "Looking up…" : "Look up") + "</button>" +
      "</div>" +
      '<p class="usage-note">Looks up a single generation by id (<code>GET /generation?id=…</code>). Prompt and completion content is never fetched — UMR never calls the OpenRouter generation-content endpoint. Missing fields render as <code>—</code>, never fabricated zeros.</p>';
    html += orGenerationResultHtml();
    return html + "</div>";
  }

  function orProviderResponses(gen) {
    if (!gen || typeof gen !== "object") return [];
    let arr = usagePickRaw(gen, ["provider_responses", "providerResponses", "providers"]);
    if (!arr) return [];
    if (typeof arr === "string") {
      try { arr = JSON.parse(arr); } catch (_) { return []; }
    }
    if (!Array.isArray(arr)) return [];
    return arr.filter(function (x) { return x && typeof x === "object"; });
  }

  function orGenerationResultHtml() {
    if (openRouterState.generationError) {
      const err = openRouterState.generationError;
      if (err && err.status === 404) {
        return '<div class="notice notice-info usage-notice">Generation not found yet — the record may be delayed or not finalized. Retry the lookup later; no values were fabricated.</div>';
      }
      return orNotice(err, "OpenRouter generation lookup");
    }
    if (!openRouterState.generationData) {
      if (openRouterState.generationLoading) return '<p class="state">Looking up generation…</p>';
      return '<p class="empty">Enter a generation id and choose Look up.</p>';
    }
    const gen = openRouterState.generationData;
    if (typeof gen !== "object" || Array.isArray(gen)) {
      return '<p class="empty">No generation data returned.</p>';
    }
    const gid = usagePickRaw(gen, ["id", "generation_id"]) || openRouterState.generationId;
    const model = usagePickRaw(gen, ["model", "model_permaslug", "resolved_model", "requested_model"]);
    const provider = usagePickRaw(gen, ["provider_name", "upstream_provider", "provider"]);
    const ts = usagePickRaw(gen, ["created_at", "timestamp", "generated_at", "time"]);
    const finish = usagePickRaw(gen, ["finish_reason", "native_finish_reason"]);
    const status = usagePickRaw(gen, ["status", "state"]);
    const byokRaw = usagePickRaw(gen, ["is_byok", "byok"]);
    const byokHtml = byokRaw === undefined ? "—" : ((byokRaw === true || byokRaw === "true") ? badge("BYOK", "info") : badge("OpenRouter credits", "muted"));
    const totalCost = orRowMoney(gen, ["total_cost", "usage", "total_cost_usd", "usage_cost"], "USD");
    const upActual = orRowMoney(gen, ["upstream_inference_cost", "upstream_inference_cost_usd", "actual_upstream_cost"], "USD");
    const estCost = orRowMoney(gen, ["estimated_upstream_cost", "estimated_upstream_cost_usd", "estimated_cost", "estimated_cost_usd"], "USD");
    const cacheDiscount = orRowMoney(gen, ["cache_discount", "cache_discount_usd"], "USD");
    const upIn = orRowMoney(gen, ["upstream_inference_input_cost", "upstream_inference_input_cost_usd"], "USD");
    const upOut = orRowMoney(gen, ["upstream_inference_output_cost", "upstream_inference_output_cost_usd"], "USD");
    const upReq = orRowMoney(gen, ["upstream_inference_request_cost", "upstream_inference_request_cost_usd"], "USD");
    const latency = usagePickNumber(gen, ["latency", "latency_ms"]);
    const genTime = usagePickNumber(gen, ["generation_time", "generation_time_ms"]);
    const modLatency = usagePickNumber(gen, ["moderation_latency", "moderation_latency_ms"]);
    const ttft = usagePickNumber(gen, ["ttft", "ttft_ms"]);
    const rows = [
      ["Generation id", gid ? "<code>" + esc(String(gid)) + "</code>" : "—"],
      ["Model", model ? "<code>" + esc(String(model)) + "</code>" : "—"],
      ["Upstream provider", provider ? esc(String(provider)) : "—"],
      ["Timestamp", orDateText(ts)],
      ["Status / finish reason", esc((status !== undefined ? String(status) : "—") + (finish !== undefined ? " · " + String(finish) : ""))],
      ["BYOK status", byokHtml],
      ["Prompt tokens", orNumText(usagePickRaw(gen, ["native_tokens_prompt", "prompt_tokens", "tokens_prompt", "native_tokens_input", "input_tokens"]))],
      ["Completion tokens", orNumText(usagePickRaw(gen, ["native_tokens_completion", "completion_tokens", "tokens_completion", "native_tokens_output", "output_tokens"]))],
      ["Cached tokens (native)", orNumText(usagePickRaw(gen, ["native_tokens_cached", "cached_tokens", "cache_read_tokens", "native_tokens_cache_read"]))],
      ["Cache-write tokens", orNumText(usagePickRaw(gen, ["native_tokens_cache_write", "cache_write_tokens"]))],
      ["Reasoning tokens", orNumText(usagePickRaw(gen, ["native_tokens_reasoning", "reasoning_tokens", "native_tokens_reasoning"]) )],
      ["Total tokens", orNumText(usagePickRaw(gen, ["native_tokens_total", "total_tokens"]))],
      ["Total cost / usage", totalCost],
      ["Upstream inference cost (BYOK actual, explicit only)", upActual],
      ["Estimated upstream market cost (informational)", estCost === "—" ? "—" : estCost + ' <span class="tag-inferred">estimate</span>'],
      ["Cache discount", cacheDiscount],
      ["Upstream split lines (not summed into total)", (upIn === "—" && upOut === "—" && upReq === "—") ? "—" :
        '<span class="currency-list">' + [upIn, upOut, upReq].join(" ") + "</span>"],
      ["Latency", orMs(latency)],
      ["Generation time", orMs(genTime)],
      ["Moderation latency", orMs(modLatency)],
      ["Time to first token (TTFT)", orMs(ttft)]
    ];
    let html = orKvList(rows);
    const prs = orProviderResponses(gen);
    html += '<h4 class="or-subhead">Provider attempts &amp; fallbacks</h4>';
    if (!prs.length) {
      html += '<p class="usage-note">No provider attempt/fallback details reported for this generation.</p>';
    } else {
      const prRows = prs.map(function (r, idx) {
        const p = usagePickRaw(r, ["provider_name", "provider", "name", "id"]);
        const st = usagePickRaw(r, ["status", "status_code", "state", "code"]);
        const lat = usagePickNumber(r, ["latency_ms", "latency", "generation_time"]);
        const by = usagePickRaw(r, ["is_byok", "byok"]);
        const fr = usagePickRaw(r, ["finish_reason", "native_finish_reason"]);
        return [
          esc(String(idx + 1)),
          p !== undefined ? "<code>" + esc(String(p)) + "</code>" : "—",
          st !== undefined ? esc(String(st)) : "—",
          lat === null ? "—" : orMs(lat),
          by === undefined ? "—" : ((by === true || by === "true") ? badge("BYOK", "info") : badge("Credits", "muted")),
          fr !== undefined ? esc(String(fr)) : "—"
        ];
      });
      html += table(["#", "Provider", "Status", "Latency", "BYOK", "Finish reason"], prRows);
    }
    return html;
  }

  function orLatestCredits(data) {
    if (!data) return null;
    if (data.latest && typeof data.latest === "object" && !Array.isArray(data.latest)) return data.latest;
    let list = null;
    if (Array.isArray(data)) list = data;
    else if (Array.isArray(data.snapshots)) list = data.snapshots;
    else if (Array.isArray(data.rows)) list = data.rows;
    else if (Array.isArray(data.items)) list = data.items;
    if (list && list.length) {
      let best = null;
      let bestTs = -Infinity;
      list.forEach(function (s) {
        if (!s || typeof s !== "object") return;
        const tsRaw = usagePickRaw(s, ["observed_at", "captured_at", "created_at", "timestamp"]);
        let ts = -Infinity;
        if (tsRaw !== undefined) {
          if (typeof tsRaw === "number" && isFinite(tsRaw)) ts = tsRaw < 1e12 ? tsRaw * 1000 : tsRaw;
          else {
            const d = new Date(String(tsRaw));
            if (!isNaN(d.getTime())) ts = d.getTime();
          }
        }
        if (best === null || ts > bestTs) { best = s; bestTs = ts; }
      });
      return best || list[list.length - 1];
    }
    if (typeof data === "object" && (
      data.total_credits !== undefined || data.total_credits_nanos !== undefined ||
      data.remaining_credit !== undefined || data.remaining_credit_nanos !== undefined ||
      data.total_usage !== undefined || data.total_usage_nanos !== undefined)) return data;
    return null;
  }

  function orCreditsCount(data) {
    if (Array.isArray(data)) return data.length;
    if (data && Array.isArray(data.snapshots)) return data.snapshots.length;
    if (data && Array.isArray(data.rows)) return data.rows.length;
    return usagePickNumber(data, ["count", "snapshot_count", "snapshots_count"]);
  }

  function orPurchasesList(data) {
    if (!data) return [];
    if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
    const list = usagePickRaw(data, ["purchases", "rows", "items", "records"]);
    if (Array.isArray(list)) return list.filter(function (x) { return x && typeof x === "object"; });
    return [];
  }

  function orCreditsCardHtml() {
    let html = '<div class="card"><div class="card-head"><h3>OpenRouter credits, purchases &amp; fees</h3>' +
      '<span class="row-status">Balance snapshot and manual purchase/fee records · per currency</span></div>';
    if (openRouterState.creditsError) {
      html += orNotice(openRouterState.creditsError, "OpenRouter credits");
    } else if (!openRouterState.credits) {
      html += '<p class="state">' + (openRouterState.loading ? "Loading credits…" : "No credits snapshot yet.") + "</p>";
    } else {
      const snap = orLatestCredits(openRouterState.credits);
      if (!snap) {
        html += '<p class="empty">No credits snapshot recorded yet.</p>';
      } else {
        const cur = snap.currency || snap.currency_code || "USD";
        const count = orCreditsCount(openRouterState.credits);
        const remaining = orRowMoney(snap, ["remaining_credit_nanos", "remaining_balance_nanos", "remaining_nanos", "remaining_credit_usd", "remaining_balance_usd", "remaining_credit", "remaining_balance", "remaining"], cur);
        const totalCredits = orRowMoney(snap, ["total_credits_nanos", "total_credits_usd", "total_credits"], cur);
        const totalUsage = orRowMoney(snap, ["total_usage_nanos", "total_usage_usd", "total_usage"], cur);
        const grantCredits = orRowMoney(snap, ["grant_credits_nanos", "grant_credits_usd", "grant_credits"], cur);
        const grantUsage = orRowMoney(snap, ["grant_usage_nanos", "grant_usage_usd", "grant_usage"], cur);
        const observed = usagePickRaw(snap, ["observed_at", "captured_at", "created_at", "timestamp"]);
        html += '<div class="or-metrics">' +
          '<div class="or-metric"><div class="or-metric-label">Remaining balance</div><div class="or-metric-value">' + remaining + "</div></div>" +
          '<div class="or-metric"><div class="or-metric-label">Total credits</div><div class="or-metric-value">' + totalCredits + "</div></div>" +
          '<div class="or-metric"><div class="or-metric-label">Total usage (lifetime)</div><div class="or-metric-value">' + totalUsage + "</div></div>" +
          '<div class="or-metric"><div class="or-metric-label">Grant credits</div><div class="or-metric-value">' + grantCredits + "</div></div>" +
          '<div class="or-metric"><div class="or-metric-label">Grant usage</div><div class="or-metric-value">' + grantUsage + "</div></div>" +
          '<div class="or-metric"><div class="or-metric-label">Captured</div><div class="or-metric-value">' + orDateText(observed) + "</div></div>" +
          "</div>";
        html += '<p class="usage-note">Snapshots recorded: <strong>' + (count === null ? "—" : esc(fmtNum(count))) +
          "</strong>. <strong>Grants caveat:</strong> grant credits/usages are active-only; the remaining balance is a snapshot asset (not an expense) and lifetime <code>total_usage</code> is not a period total — compare against a range delta in reconciliation. Currency is never mixed or FX-converted.</p>";
      }
    }
    html += '<h4 class="or-subhead">Credit purchases (manual records)</h4>';
    html += '<p class="usage-note">OpenRouter exposes no purchase-history or create-purchase API — records below are manual/CSV only. Purchases are prepayments (cash flow), not inference spend; platform fees are kept separate and neither is double-counted as inference expense.</p>';
    if (openRouterState.purchasesError) {
      html += orNotice(openRouterState.purchasesError, "OpenRouter purchases");
    } else {
      const list = orPurchasesList(openRouterState.purchases);
      if (!list.length) {
        html += '<p class="empty">No purchase records yet.</p>';
      } else {
        const body = list.map(function (p) {
          const cur = p.currency || p.currency_code || "unspecified";
          return [
            orDateText(usagePickRaw(p, ["purchased_at", "date", "purchased_on", "created_at"])),
            orRowMoney(p, ["credit_amount_nanos", "credit_amount_usd", "credit_amount"], cur),
            orRowMoney(p, ["platform_fee_nanos", "platform_fee_usd", "platform_fee"], cur),
            orRowMoney(p, ["total_charged_nanos", "total_charged_usd", "total_charged"], cur),
            esc(String(usagePickRaw(p, ["source", "kind"]) || "manual")),
            p.external_id ? "<code>" + esc(String(p.external_id)) + "</code>" : "—",
            esc(String(usagePickRaw(p, ["notes", "note", "memo"]) || "—"))
          ];
        });
        html += table(["Date", "Credit amount", "Platform fee", "Total charged", "Kind", "Reference", "Note"], body);
      }
    }
    html += '<div class="or-actions"><button type="button" class="btn btn-sm" data-or-action="add-purchase"' +
      (orUnavailable(openRouterState.purchasesError) ? " disabled" : "") + ">Add purchase…</button></div></div>";
    return html;
  }

  function orDerivedReconcileMaps(report) {
    const act = usageAsObj(report.activity);
    const gens = usageAsObj(report.generations);
    const cred = usageAsObj(report.credits);
    const pur = usageAsObj(report.purchases);
    const totals = usageAsObj(usagePickRaw(report, ["currency_totals", "totals"]) || {});
    const analytics = usageAsObj(report.analytics);
    function defCurFor(section) {
      return (section && section.currency) || report.currency || "unspecified";
    }
    function fromSection(section, keys, defCur) {
      if (!section || typeof section !== "object") return {};
      const hit = orFirstKeyRaw(section, keys);
      if (!hit) return {};
      return orMoneyToMap(hit.raw, hit.key, section.currency || defCur || "unspecified");
    }
    function firstMap(list) {
      for (let i = 0; i < list.length; i++) {
        if (list[i] && Object.keys(list[i]).length) return list[i];
      }
      return {};
    }
    const actDef = defCurFor(act);
    const genDef = defCurFor(gens);
    const credDef = defCurFor(cred);
    const purDef = defCurFor(pur);

    const activity = firstMap([
      fromSection(act, ["usage", "usage_nanos", "usage_usd", "spend", "usage_spend", "total_usage", "cost"], actDef),
      fromSection(totals, ["activity_spend", "activity", "activity_usage"], actDef)
    ]);
    const generation = firstMap([
      fromSection(gens, ["recorded_cost", "total_cost", "actual_cost", "actual_spend", "total_cost_nanos", "generation_cost", "cost"], genDef),
      fromSection(totals, ["generation_cost", "generations", "generation_recorded_cost", "generation_total"], genDef)
    ]);
    const credits = firstMap([
      fromSection(cred, ["consumed", "credits_consumed", "total_usage", "usage", "delta_usage", "delta", "total_usage_nanos"], credDef),
      fromSection(totals, ["credits_consumed", "credits", "credits_usage", "credits_total"], credDef)
    ]);
    const byokEstimated = firstMap([
      fromSection(gens, ["byok_estimated", "estimated_upstream_cost", "estimated_upstream", "estimated_byok", "byok_estimate"], genDef),
      fromSection(act, ["byok_estimated", "estimated_byok", "estimated_upstream_cost"], actDef),
      fromSection(analytics, ["byok_usage", "byok_usage_estimate", "estimated_byok", "byok_estimated"], defCurFor(analytics))
    ]);
    const byokActual = firstMap([
      fromSection(gens, ["byok_actual", "actual_upstream_cost", "upstream_inference_cost", "actual_upstream"], genDef),
      fromSection(act, ["byok_usage_inference", "byok_usage_inference_nanos", "byok_actual"], actDef),
      fromSection(totals, ["byok_actual", "byok_actual_cost", "actual_upstream"], "unspecified")
    ]);
    const purchaseFees = firstMap([
      fromSection(pur, ["platform_fee", "platform_fees", "fee_total", "platform_fee_total", "platform_fee_nanos", "purchase_fees"], purDef),
      fromSection(totals, ["purchase_fees", "platform_fees", "purchase_fee"], "unspecified")
    ]);
    const purchasesCharged = firstMap([
      fromSection(pur, ["total_charged", "total_charged_total", "purchases_total_charged", "charged_total"], purDef),
      fromSection(totals, ["purchases_total_charged", "purchases_charged"], "unspecified")
    ]);
    const remaining = firstMap([
      fromSection(cred, ["remaining_credit", "remaining_balance", "remaining", "remaining_credit_nanos", "remaining_nanos"], credDef),
      fromSection(totals, ["remaining_balance", "remaining_credit"], credDef)
    ]);
    let totalSpend = firstMap([
      fromSection(totals, ["total_spend", "total"], "unspecified"),
      fromSection(report, ["total_spend"], defCurFor(report))
    ]);
    if (!Object.keys(totalSpend).length) totalSpend = orMapAdd(credits, byokActual);

    return {
      activity: activity,
      generation: generation,
      credits: credits,
      byok_estimated: byokEstimated,
      byok_actual: byokActual,
      purchase_fees: purchaseFees,
      purchases_charged: purchasesCharged,
      remaining: remaining,
      total_spend: totalSpend
    };
  }

  function orExplicitCurrencyItems(raw) {
    if (Array.isArray(raw)) {
      return raw.filter(function (x) { return x && typeof x === "object"; });
    }
    if (raw && typeof raw === "object") {
      const keys = Object.keys(raw);
      if (!keys.length) return [];
      const looksCur = keys.every(function (k) {
        return /^(unspecified|[A-Z]{3,8})$/.test(k) && raw[k] && typeof raw[k] === "object" && !Array.isArray(raw[k]);
      });
      if (looksCur) {
        return keys.map(function (k) {
          return Object.assign({ currency: k }, raw[k]);
        });
      }
    }
    return [];
  }

  function orComparisonTableHtml(report) {
    const explicitRaw = usagePickRaw(report, ["currency_comparison", "comparison", "currency_rows", "currencies", "by_currency"]);
    const items = orExplicitCurrencyItems(explicitRaw);
    let rows = [];
    if (items.length) {
      rows = items.map(function (item) {
        const cur = usageCurrencyLabel(usagePickRaw(item, ["currency", "code", "currency_code"]) || "unspecified");
        const cells = OR_METRIC_DEFS.map(function (def) {
          const hit = orFirstKeyRaw(item, def.keys);
          if (!hit) return "—";
          const defCur = item.currency || cur;
          return orMapHtml(orMoneyToMap(hit.raw, /nanos/i.test(hit.key) ? hit.key : "amount", defCur));
        });
        return [esc(cur)].concat(cells);
      });
    } else {
      const maps = orDerivedReconcileMaps(report);
      const currencies = {};
      OR_METRIC_DEFS.forEach(function (def) {
        Object.keys(maps[def.id] || {}).forEach(function (c) { currencies[c] = true; });
      });
      Object.keys(currencies).sort().forEach(function (cur) {
        const cells = OR_METRIC_DEFS.map(function (def) {
          const val = maps[def.id] && maps[def.id][cur];
          if (val === undefined || val === null || !isFinite(Number(val))) return "—";
          return '<span class="currency-badge">' + esc(cur) + " " + esc(usageFmtAmount(Number(val))) + "</span>";
        });
        rows.push([esc(cur)].concat(cells));
      });
    }
    if (!rows.length) return '<p class="empty">No reconciliation totals available.</p>';
    return table(
      ["Currency", "Activity spend", "Generation recorded cost", "Credits consumed", "BYOK estimated (info)", "BYOK actual", "Purchase fees", "Purchases charged", "Remaining balance", "Total spend"],
      rows
    );
  }

  function orDiscrepancyKey(kind) {
    return String(kind === undefined || kind === null ? "" : kind).toLowerCase().replace(/[^a-z]/g, "");
  }

  function orDiscrepancyLabel(kind) {
    const key = orDiscrepancyKey(kind);
    const labels = {
      rounding: "Rounding",
      incompleteimport: "Incomplete import",
      delayedrecord: "Delayed record",
      periodmismatch: "Period mismatch",
      scopemismatch: "Scope mismatch",
      missingactivitywindow: "Missing activity window",
      missinggenerationlink: "Missing generation link",
      currencymismatch: "Currency mismatch",
      unknown: "Unknown"
    };
    if (labels[key]) return labels[key];
    const raw = String(kind === undefined || kind === null || kind === "" ? "unknown" : kind);
    return raw.replace(/[_-]+/g, " ").replace(/\b\w/g, function (c) { return c.toUpperCase(); });
  }

  function orDiscrepancyBadgeKind(kind) {
    const key = orDiscrepancyKey(kind);
    if (["rounding", "delayedrecord", "periodmismatch"].indexOf(key) !== -1) return "info";
    if (["missingactivitywindow", "missinggenerationlink"].indexOf(key) !== -1) return "warn";
    if (["incompleteimport", "scopemismatch", "currencymismatch", "unknown"].indexOf(key) !== -1) return "err";
    return "warn";
  }

  function orEvidenceHtml(ev) {
    if (ev === undefined || ev === null || ev === "") return "—";
    let s;
    if (typeof ev === "string") s = ev;
    else if (typeof ev === "number" || typeof ev === "boolean") s = String(ev);
    else {
      try { s = JSON.stringify(ev); } catch (_) { s = String(ev); }
    }
    if (s.length > 320) s = s.slice(0, 317) + "…";
    return esc(s);
  }

  function orReconciliationHtml(rawReport) {
    let report = rawReport;
    if (Array.isArray(report)) report = { discrepancies: report };
    report = usageAsObj(report);
    let html = "";
    const range = usagePickRaw(report, ["range", "date_range"]);
    if (range) html += '<p class="usage-note">Reconciliation range: <code>' + orValueText(range) + "</code></p>";
    const act = usageAsObj(report.activity);
    const coverage = usagePickRaw(act, ["coverage_window", "coverage", "date_range", "dates", "range"]);
    if (coverage) html += '<p class="usage-note">Activity coverage: <code>' + orValueText(coverage) + "</code></p>";
    html += '<h4 class="or-subhead">Per-currency comparison</h4>';
    html += orComparisonTableHtml(report);
    html += '<h4 class="or-subhead">Discrepancies</h4>';
    let discrepancies = [];
    if (Array.isArray(report.discrepancies)) discrepancies = report.discrepancies;
    else if (Array.isArray(report.issues)) discrepancies = report.issues;
    if (!discrepancies.length) {
      html += '<p class="usage-note">No discrepancies returned by the reconciliation report for this scope.</p>';
    } else {
      const rows = discrepancies.map(function (d) {
        d = usageAsObj(d);
        const kindRaw = usagePickRaw(d, ["kind", "classification", "type", "class"]) || "unknown";
        const amountRaw = usagePickRaw(d, ["amount", "currency_amount", "difference"]);
        const cur = usagePickRaw(d, ["currency"]) || "unspecified";
        const amountHtml = amountRaw === undefined ? "—" : orMapHtml(orMoneyToMap(amountRaw, "amount", cur));
        const evidence = usagePickRaw(d, ["evidence", "detail", "details", "message", "note"]);
        return [badge(orDiscrepancyLabel(kindRaw), orDiscrepancyBadgeKind(kindRaw)), amountHtml, orEvidenceHtml(evidence)];
      });
      html += table(["Classification", "Amount", "Evidence"], rows);
    }
    return html;
  }

  function orReconciliationCardHtml() {
    const unavailable = orUnavailable(openRouterState.reconcileError);
    let html = '<div class="card"><div class="card-head"><h3>OpenRouter reconciliation</h3>' +
      '<span class="row-status">Activity vs generation costs vs credits vs BYOK vs purchases/fees · per currency</span></div>';
    html += '<div class="or-toolbar">' +
      '<div class="field"><label for="or-reconcile-from">From (optional)</label>' +
      '<input id="or-reconcile-from" class="settings-input" type="date" value="' + esc(openRouterState.reconcileFrom) + '" aria-label="Reconcile from date"></div>' +
      '<div class="field"><label for="or-reconcile-to">To (optional)</label>' +
      '<input id="or-reconcile-to" class="settings-input" type="date" value="' + esc(openRouterState.reconcileTo) + '" aria-label="Reconcile to date"></div>' +
      '<button type="button" class="btn btn-sm" data-or-action="reconcile"' + (openRouterState.reconcileLoading || unavailable ? " disabled" : "") + ">" +
      (openRouterState.reconcileLoading ? "Running…" : "Run reconciliation") + "</button></div>";
    if (openRouterState.reconcileError) {
      html += orNotice(openRouterState.reconcileError, "OpenRouter reconciliation");
    } else if (!openRouterState.reconcile) {
      html += '<p class="state">' + ((openRouterState.loading || openRouterState.reconcileLoading) ? "Loading reconciliation…" : "No reconciliation report yet.") + "</p>";
    } else {
      html += orReconciliationHtml(openRouterState.reconcile);
    }
    html += '<p class="usage-note"><strong>Anti-double-count:</strong> credits consumed (inference) and BYOK actual upstream cost are the expense columns; credit purchase fees and purchases charged are separate cash-flow/prepayment records — purchases are not double-counted as inference spend; estimates are informational only and shown separately. All totals are per currency — never mixed or FX-converted.</p>';
    html += '</div>';
    return html;
  }

  function orParseMoneyInput(raw, label, positive) {
    const s = String(raw === undefined || raw === null ? "" : raw).trim();
    if (!s) throw new Error(label + " is required.");
    const n = Number(s);
    if (!isFinite(n) || n < 0) throw new Error(label + " must be a non-negative number.");
    if (positive && n <= 0) throw new Error(label + " must be greater than zero.");
    return n;
  }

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
        if (!window.confirm((isRotate ? "Rotate" : "Connect") + " the OpenRouter connection to reference " + secretRef + "?\n\nOnly the reference string is sent; key material stays in UMR secrets.")) {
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
    if (!window.confirm("Revoke the OpenRouter connection" + (info.ref ? " (" + String(info.ref) + ")" : "") + "?\n\nUMR will refuse further OpenRouter calls until the connection is reconnected. No OpenRouter-side key is deleted automatically.")) {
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
    if (!window.confirm("Import OpenRouter activity aggregates" + rangeText + "?\n\nProvider aggregates only — no individual request rows are created. Dates outside the 30-day API window are reported explicitly (never an empty success).")) {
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
        if (!window.confirm("Record a " + currency + " " + usageFmtAmount(amount) + " credit purchase" +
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
    if (!window.confirm("Prune usage data older than the configured retention window?\n\nThis permanently deletes old usage events and allowance snapshots and cannot be undone.")) {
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

  // -- Stats / telemetry tab -------------------------------------------------
  let statsRequestId = 0;

  async function showStats() {
    const requestId = ++statsRequestId;
    loading("stats");
    try {
      const data = await api("/api/v1/stats");
      if (requestId !== statsRequestId || activeTab !== "stats") return;
      renderStats(data);
    } catch (err) {
      if (requestId !== statsRequestId || activeTab !== "stats") return;
      showError(err);
    }
  }

  function renderStats(data) {
    const g = data.gateway || {};
    const usage = g.usage || null;
    const running = !!g.running;

    let html = pageHeader("Stats", "Gateway usage, per-model breakdown, and local server telemetry");
    html += '<div class="row"><button id="stats-refresh-btn" class="btn">Refresh</button></div>';

    const cards = [
      ["Requests", usage ? fmtNum(usage.requests) : "—"],
      ["Total Tokens", usage ? fmtNum(usage.total_tokens) : "—"],
      ["Prompt Tokens", usage ? fmtNum(usage.prompt_tokens) : "—"],
      ["Output Tokens", usage ? fmtNum(usage.completion_tokens) : "—"],
      ["Estimated Cost (USD)", usage ? fmtCost(usage.estimated_cost) : "—"],
      ["Last Latency (ms)", usage ? fmtLatency(usage.last_latency_ms) : "—"]
    ];
    html += '<div class="cards">';
    cards.forEach(function (c) {
      html += '<div class="stat"><div class="label">' + esc(c[0]) +
        '</div><div class="value">' + esc(c[1]) + "</div></div>";
    });
    html += "</div>";

    html += '<div class="card"><h3>Gateway</h3><p>Status: ' +
      (running ? badge("Running", "ok") : badge("Stopped", "muted"));
    if (running && g.url) {
      html += ' · URL: <code>' + esc(g.url) + "</code>";
    }
    html += "</p>";
    if (!usage) {
      html += '<p class="state">Start the gateway in the Gateway tab to collect live usage.</p>';
    }
    html += "</div>";

    const modelRows = [];
    if (usage && usage.models) {
      Object.keys(usage.models).sort().forEach(function (model) {
        const m = usage.models[model] || {};
        modelRows.push([
          "<code>" + esc(model) + "</code>",
          esc(fmtNum(m.requests || 0)),
          esc(fmtNum(m.prompt_tokens || 0)),
          esc(fmtNum(m.completion_tokens || 0)),
          esc(fmtNum(m.total_tokens || 0)),
          esc(fmtCost(m.estimated_cost || 0))
        ]);
      });
    }
    html += '<div class="card"><h3>Per-model usage</h3>' +
      table(["Model", "Requests", "Prompt", "Output", "Total", "Cost"], modelRows) +
      "</div>";

    html += '<div class="card"><h3>Local servers telemetry</h3>' +
      '<div id="stats-local"><p class="state">Loading local telemetry…</p></div></div>';

    const activity = data.activity || {};
    const counts = activity.counts || {};
    const runs = (activity.sync_history || []).map(function (r) {
      return [esc(r.kind), esc(r.at), "<code>" + esc(JSON.stringify(r.detail)) + "</code>"];
    });
    html += '<div class="card"><h3>Activity</h3>' +
      '<p>Recorded write runs: ' + esc(counts.total === undefined ? 0 : counts.total) + "</p>" +
      table(["Kind", "When (unix)", "Detail"], runs) + "</div>";

    const server = data.server || {};
    html += '<div class="card"><h3>Server</h3><p>Version <code>' + esc(server.version || "—") +
      "</code> · OS <code>" + esc(server.os || "—") + "</code> · Registry <code>" +
      esc(server.registry_path || "—") + "</code></p></div>";

    setHtml(html);

    const refreshBtn = document.getElementById("stats-refresh-btn");
    if (refreshBtn) {
      refreshBtn.addEventListener("click", function () {
        showStats();
      });
    }
    loadStatsLocalTelemetry();
  }

  async function loadStatsLocalTelemetry() {
    const initial = document.getElementById("stats-local");
    if (!initial) return;
    initial.innerHTML = '<p class="state">Loading local telemetry…</p>';
    try {
      const data = await api("/api/v1/discovery/local");
      if (activeTab !== "stats") return;
      const el = document.getElementById("stats-local");
      if (!el) return;
      const servers = data.servers || [];
      if (!servers.length) {
        el.innerHTML = '<p class="empty">No local servers configured.</p>';
        return;
      }
      let h = "";
      servers.forEach(function (s) {
        if (!s.reachable) {
          h += '<div class="local-row local-unreachable"><p><code>' + esc(s.url) + "</code> " +
            badge("unreachable", "muted") + "</p></div>";
          return;
        }
        const st = s.stats;
        const drift = s.drift || {};
        h += '<div class="local-row"><p><code>' + esc(s.url) + "</code> " +
          badge("reachable", "ok") + " " + localDriftSummary(drift) + "</p>" +
          localTelemetryLine(st) + "</div>";
      });
      el.innerHTML = h;
    } catch (err) {
      if (activeTab !== "stats") return;
      const el = document.getElementById("stats-local");
      if (el) {
        el.innerHTML = '<div class="notice notice-err">' + esc(err.message) + "</div>";
      }
    }
  }

  async function showGateway(notice) {
    loading("gateway");
    try {
      const status = await api("/api/v1/gateway/status");
      renderGateway(status, notice);
    } catch (err) {
      showError(err);
    }
  }

  function renderGateway(status, notice) {
    const running = !!status.running;
    let html = pageHeader("Gateway", "Loopback OpenAI-compatible inference gateway");
    if (notice) html += notice;
    html += '<div class="card">';
    html += "<p>Status: " +
      (running ? badge("Running", "ok") : badge("Stopped", "muted")) + "</p>";
    if (running && status.url) {
      const base = String(status.url).replace(/\/$/, "");
      const modelsUrl = base + "/v1/models";
      html +=
        "<p>URL: <code>" + esc(base + "/") + "</code> " +
        '· <a href="' + esc(modelsUrl) + '" target="_blank" rel="noopener">/v1/models</a></p>' +
        '<p class="state">Loopback only (127.0.0.1). Stop the gateway when you no longer need it.</p>' +
        '<div class="row"><button id="gateway-stop-btn" class="btn btn-danger">Stop gateway…</button></div>';
    } else {
      html +=
        '<div class="row">' +
        '<div class="field"><label for="gateway-port">Port</label>' +
        '<input id="gateway-port" type="number" min="0" max="65535" value="8765"></div>' +
        '<button id="gateway-start-btn" class="btn btn-primary">Start gateway…</button>' +
        "</div>";
      if (status.note) {
        html += '<p class="state">' + esc(status.note) + "</p>";
      }
    }
    html += "</div>";
    setHtml(html);

    const startBtn = document.getElementById("gateway-start-btn");
    if (startBtn) {
      startBtn.addEventListener("click", async function () {
        const portInput = document.getElementById("gateway-port");
        const raw = portInput ? portInput.value.trim() : "8765";
        const port = raw === "" ? 8765 : Number(raw);
        if (!Number.isInteger(port) || port < 0 || port > 65535) {
          alert("Port must be an integer between 0 and 65535 (0 chooses a free port).");
          return;
        }
        const target = port === 0 ? "an OS-chosen loopback port" : "127.0.0.1:" + port;
        if (!window.confirm("Start the inference gateway on " + target + "?")) return;
        startBtn.disabled = true;
        try {
          const res = await api("/api/v1/gateway/start", {
            body: { port: port, confirm: true }
          });
          await showGateway(
            '<div class="notice notice-ok">Gateway started at <code>' + esc(res.url) + "</code>" +
            (res.already_running ? " (was already running)" : "") + ".</div>"
          );
        } catch (err) {
          await showGateway(
            '<div class="notice notice-err">Could not start gateway: ' + esc(err.message) + "</div>"
          );
        }
      });
    }

    const stopBtn = document.getElementById("gateway-stop-btn");
    if (stopBtn) {
      stopBtn.addEventListener("click", async function () {
        if (!window.confirm("Stop the inference gateway? In-flight requests may finish.")) return;
        stopBtn.disabled = true;
        try {
          await api("/api/v1/gateway/stop", { body: { confirm: true } });
          await showGateway('<div class="notice notice-ok">Gateway stopped.</div>');
        } catch (err) {
          await showGateway(
            '<div class="notice notice-err">Could not stop gateway: ' + esc(err.message) + "</div>"
          );
        }
      });
    }
  }

  const renderers = {
    dashboard: showDashboard,
    stats: showStats,
    usage: showUsage,
    providers: showProviders,
    models: showModels,
    deployments: showDeployments,
    profiles: showProfiles,
    agents: showAgents,
    import: showImport,
    sync: showSync,
    settings: showSettings,
    gateway: showGateway
  };

  function showTab(name) {
    const tab = String(name || "").replace(/^#\/?/, "").toLowerCase();
    if (!renderers[tab]) return false;
    // In settings-window mode only the Settings view exists; other tab
    // requests are harmless no-ops (the main nav is hidden).
    if (settingsWindowMode && tab !== "settings") return false;
    activeTab = tab;
    const btn = tabs.querySelector('button[data-tab="' + tab + '"]');
    tabs.querySelectorAll("button[data-tab]").forEach(function (b) {
      b.classList.toggle("active", b === btn);
    });
    const titleEl = document.getElementById("topbar-title");
    if (titleEl) titleEl.textContent = btn ? btn.textContent.trim() : tab;
    renderers[tab]();
    return true;
  }

  // Called by the desktop shell (Settings… menu item / window event) and from
  // hash links such as #settings.
  window.__umrShowTab = showTab;

  tabs.addEventListener("click", function (event) {
    const btn = event.target.closest("button[data-tab]");
    if (!btn) return;
    showTab(btn.getAttribute("data-tab"));
  });

  function tabFromHash() {
    const raw = String(location.hash || "").replace(/^#\/?/, "").toLowerCase();
    return raw === "settings-window" ? "" : raw;
  }

  window.addEventListener("hashchange", function () {
    if (settingsWindowMode) return;
    const tab = tabFromHash();
    if (tab && renderers[tab] && tab !== activeTab) showTab(tab);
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
      renderers[activeTab]();
    }
  }
})();
