import { ALL_PROTOCOLS, api, badge, caches, checkboxField, errHtml, esc, field, findById, loading, openModal, pageHeader, parseJsonInput, readForm, requireValue, rowActions, selectInput, setHtml, setNotice, showError, table, textInput, textareaInput, umrConfirm, view } from "./core.js";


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
  if (!await umrConfirm(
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

// Register the UMR inference gateway as a local provider and ask which
// tools (sync writers: OpenCode, Pi) should be configured to use it.
async function addUmrGatewayProvider() {
  let port = 8765;
  let agents = [];
  try {
    const gw = await api("/api/v1/gateway/status");
    if (gw && gw.running && gw.url) {
      const m = String(gw.url).match(/:(\d+)/);
      if (m) port = Number(m[1]);
    } else if (gw && Number.isFinite(Number(gw.port)) && Number(gw.port) > 0) {
      port = Number(gw.port);
    }
  } catch (_) { /* fall back to the default port */ }
  try {
    const data = await api("/api/v1/agents");
    agents = data.agents || [];
  } catch (_) { agents = []; }
  let deployments = [];
  try {
    const d = await api("/api/v1/deployments");
    deployments = d.deployments || [];
  } catch (_) { deployments = []; }
  let disabledModels = {};
  try {
    const ms = await api("/api/v1/models");
    (ms.models || []).forEach(function (m) {
      if (m && m.enabled === false) disabledModels[m.id] = true;
    });
  } catch (_) {}
  let profilesPayload = { profiles: [] };
  try { profilesPayload = await api("/api/v1/profiles"); } catch (_) {}

  // Gateway-served model ids: unique model_id of available deployments with
  // an enabled provider and an enabled model. Prefer the default profile's
  // primary deployment.
  const seenModels = {};
  const modelOptions = [];
  deployments.forEach(function (d) {
    if (d.available === false) return;
    const prov = (caches.providers || []).find(function (p) { return p.id === d.provider; });
    if (prov && prov.enabled === false) return;
    const mid = d.model_id || d.model || "";
    if (!mid || seenModels[mid]) return;
    if (disabledModels[d.model || mid] || disabledModels[mid]) return;
    seenModels[mid] = true;
    modelOptions.push({ value: mid, label: mid + " (" + (d.provider || "?") + ")" });
  });
  let preferredModel = "";
  const defaultProfileId = profilesPayload && profilesPayload.default_profile;
  if (defaultProfileId) {
    const prof = (profilesPayload.profiles || []).find(function (p) { return p.id === defaultProfileId; });
    if (prof && prof.deployment) {
      const dep = deployments.find(function (d) { return d.id === prof.deployment; });
      if (dep) preferredModel = dep.model_id || dep.model || "";
    }
  }
  if (!preferredModel && modelOptions.length) preferredModel = modelOptions[0].value;

  const baseUrl = "http://127.0.0.1:" + port + "/v1";
  // Only OpenCode and Pi have config sync writers; the rest are import-only.
  const detected = ["opencode", "pi"]
    .map(function (id) {
      const a = agents.find(function (x) { return x.id === id; });
      if (!a || !a.detected) return null;
      const inst = (a.installations || [])[0];
      const path = inst && inst.config_paths && inst.config_paths[0] ? inst.config_paths[0] : "";
      if (!path) return null;
      return { id: id, label: a.display_name || id, path: path };
    })
    .filter(Boolean);

  let html =
    '<p class="field-help">Adds local provider <code>umr-gateway</code> at <code>' + esc(baseUrl) +
    "</code> (authentication none, loopback only) to the registry, then optionally configures the selected tools to use the central UMR gateway.</p>";
  if (detected.length) {
    html += '<div class="form-grid"><div class="field field-wide"><label>Configure which tools to use the UMR gateway</label>' +
      detected.map(function (d, i) {
        return '<label class="check-field" for="umr-gw-agent-' + esc(d.id) + '">' +
          '<input id="umr-gw-agent-' + esc(d.id) + '" class="umr-gateway-agent" type="checkbox" value="' + esc(d.id) +
          '" data-path="' + esc(d.path) + '" checked> <span>' + esc(d.label) +
          ' <span class="state">(' + esc(d.path) + ')</span></span></label>';
      }).join("") +
      "</div>" +
      '<div class="field field-wide"><label class="check-field" for="umr-gw-set-default">' +
      '<input id="umr-gw-set-default" type="checkbox" checked> ' +
      "<span>Set UMR gateway as the default model for the selected tools</span></label></div>" +
      (modelOptions.length
        ? field("default_model", "Default gateway model", selectInput("default_model", modelOptions, preferredModel), { wide: true, wrapperId: "umr-gw-default-model-field" })
        : '') +
      "</div>" +
      '<p class="field-help">Syncing writes each tool\'s config (a backup is created first). Leave the tools unchecked to only add the provider to the registry.</p>' +
      '<p class="field-help">Default: OpenCode gets top-level <code>model: umr-gateway/&lt;model&gt;</code>; Pi gets <code>defaultProvider</code>/<code>defaultModel</code> in its settings.json.</p>';
  } else {
    html += '<p class="state">No sync-capable tools detected (OpenCode, Pi). The provider will only be added to the registry — run Sync later from the Sync tab.</p>';
  }
  html += '<p class="field-help">Other tools (Aider, Codex, Claude, Gemini) are import-only — they have no config sync writer.</p>';

  openModal({
    title: "Add UMR gateway",
    html: html,
    submitLabel: "Add & configure",
    onSave: async function (form) {
      const selected = Array.from(form.querySelectorAll(".umr-gateway-agent"))
        .filter(function (cb) { return cb.checked; })
        .map(function (cb) { return { id: cb.value, path: cb.getAttribute("data-path") }; });
      const setDefaultCb = form.querySelector("#umr-gw-set-default");
      const setDefault = !!(setDefaultCb && setDefaultCb.checked) && selected.length > 0;
      const modelSelect = form.querySelector("#f-default_model");
      const defaultModel = modelSelect ? modelSelect.value : "";
      if (setDefault && !defaultModel) {
        throw new Error("Pick a default gateway model (or untick 'Set UMR gateway as the default model').");
      }

      const existing = (caches.providers || []).find(function (p) { return p.id === "umr-gateway"; });
      let providerNote;
      if (!existing) {
        await api("/api/v1/providers", {
          body: {
            id: "umr-gateway",
            name: "UMR Gateway",
            kind: "local",
            protocol: "openai-chat-completions",
            base_url: baseUrl,
            authentication: { type: "none" },
            enabled: true,
            confirm: true
          }
        });
        providerNote = "provider <code>umr-gateway</code> added at <code>" + esc(baseUrl) + "</code>";
      } else if (existing.base_url !== baseUrl) {
        await api("/api/v1/providers/umr-gateway", {
          method: "PUT",
          body: { confirm: true, base_url: baseUrl }
        });
        providerNote = "provider <code>umr-gateway</code> base URL updated to <code>" + esc(baseUrl) + "</code>";
      } else {
        providerNote = "provider <code>umr-gateway</code> already present at <code>" + esc(baseUrl) + "</code>";
      }

      const syncNotes = [];
      let hadFailure = false;
      for (const t of selected) {
        try {
          const res = await api("/api/v1/sync/apply", {
            body: { agent: t.id, agent_config: t.path, ownership: "umr", confirm: true }
          });
          syncNotes.push(esc(t.id) + ": " + esc((res.changes || []).length) + " change(s)");
        } catch (err) {
          hadFailure = true;
          syncNotes.push(esc(t.id) + ": failed — " + esc(err.message));
        }
      }
      const defaultNotes = [];
      if (setDefault) {
        for (const t of selected) {
          try {
            const dmBody = {
              confirm: true,
              provider: "umr-gateway",
              model: defaultModel,
              config_file: t.path
            };
            // OpenCode uses gateway discovery; Pi's discovery comes from the
            // provider extension — only write a static model list when neither applies.
            if (t.id !== "pi") {
              dmBody.models = modelOptions.map(function (o) { return o.value; });
            }
            await api("/api/v1/agents/" + encodeURIComponent(t.id) + "/default-model", { body: dmBody });
            defaultNotes.push(esc(t.id));
          } catch (err) {
            hadFailure = true;
            defaultNotes.push(esc(t.id) + " failed — " + esc(err.message));
          }
        }
      }
      let piExtNote = "";
      if (selected.some(function (t) { return t.id === "pi"; })) {
        try {
          const er = await api("/api/v1/agents/pi/extension", { body: { confirm: true } });
          piExtNote = " · pi extension " + (er.updated ? "installed" : "up to date");
        } catch (err) {
          hadFailure = true;
          piExtNote = " · pi extension failed — " + esc(err.message);
        }
      }
      const parts = [providerNote];
      if (syncNotes.length) parts.push("synced " + syncNotes.join("; "));
      if (defaultNotes.length) parts.push("default model umr-gateway/" + esc(defaultModel) + " set for " + defaultNotes.join(", "));
      if (piExtNote) parts.push(piExtNote.trim());
      setNotice(hadFailure ? "warn" : "ok", parts.join(" · "));
      await showProviders();
    }
  });
}

async function showProviders() {
  loading("providers");
  try {
    const data = await api("/api/v1/providers");
    caches.providers = data.providers || [];
    const rows = caches.providers.map(function (p) {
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
        '<button id="add-umr-gateway-btn" class="btn btn-sm" title="Register a local provider pointing at the UMR inference gateway">Add UMR gateway</button> ' +
          '<button id="add-provider-btn" class="btn btn-primary btn-sm">Add provider</button>'
      ) +
        '<div class="card">' +
        table(["ID", "Name", "Kind", "Protocol", "Base URL", "State", "Credential ref", ""], rows) +
        "</div>"
    );
    const addBtn = document.getElementById("add-provider-btn");
    if (addBtn) addBtn.addEventListener("click", function () { openProviderModal(null); });
    const umrBtn = document.getElementById("add-umr-gateway-btn");
    if (umrBtn) umrBtn.addEventListener("click", addUmrGatewayProvider);
    view.querySelectorAll("[data-edit-provider]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        const p = findById(caches.providers, btn.getAttribute("data-edit-provider"));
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
export { addUmrGatewayProvider, deleteProvider, openProviderModal, showProviders };
