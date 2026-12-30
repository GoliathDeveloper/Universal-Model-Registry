import { AGENT_KINDS, AGENT_KIND_LABELS, api, badge, caches, checkboxField, errHtml, esc, field, findById, list, loading, openModal, pageHeader, readForm, requireValue, rowActions, selectInput, setHtml, setNotice, showError, table, textInput, toast, umrConfirm, umrPrompt, view } from "./core.js";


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
  if (!await umrConfirm('Delete registry agent "' + id + '"?\n\nA registry backup will be created first.')) return;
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
    caches.registryAgents = data.registry_agents || [];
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
        caches.registryAgents.map(function (a) {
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
        const a = findById(caches.registryAgents, btn.getAttribute("data-edit-agent"));
        if (a) openAgentModal(a);
      });
    });
    view.querySelectorAll("[data-del-agent]").forEach(function (btn) {
      btn.addEventListener("click", function () { deleteAgent(btn.getAttribute("data-del-agent")); });
    });

    view.querySelectorAll("[data-inspect-agent]").forEach(function (btn) {
      btn.addEventListener("click", async function () {
        const id = btn.getAttribute("data-inspect-agent");
        const configFile = await umrPrompt(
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
export { agentKindLabel, deleteAgent, inspectResult, openAgentModal, renderInspectPanel, showAgents };
