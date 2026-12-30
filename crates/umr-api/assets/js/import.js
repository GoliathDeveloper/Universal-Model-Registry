import { api, badge, esc, field, list, loading, localDriftSummary, localTelemetryLine, pageHeader, setHtml, table, umrAlert, umrConfirm } from "./core.js";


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
      if (!await umrConfirm(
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
let importForm = { agent: "opencode", file: "" };
let importDetectedPaths = {};

async function showImport() {
  let html = pageHeader("Import & Discovery", "Preview an agent configuration import before writing anything");
  const agents = ["opencode", "pi", "aider", "codex", "claude", "gemini"];
  const optionsHtml = agents.map(function (a) {
    return '<option value="' + a + '"' + (importForm.agent === a ? " selected" : "") + ">" + a + "</option>";
  }).join("");
  html +=
    '<div class="card"><h3>Preview import (read-only)</h3>' +
    '<p class="state">Builds an import proposal from an agent config without writing. Applying requires explicit confirmation and creates a registry backup first. Literal secrets are never persisted.</p>' +
    '<div class="row">' +
    '<div class="field"><label for="import-agent">Agent</label><select id="import-agent">' +
    optionsHtml +
    "</select></div>" +
    '<div class="field"><label for="import-file">Config file</label><input id="import-file" value="' + esc(importForm.file) + '" placeholder="/path/to/opencode.jsonc"></div>' +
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

  const agentEl = document.getElementById("import-agent");
  const fileEl = document.getElementById("import-file");
  if (agentEl) {
    agentEl.addEventListener("change", function () {
      const prev = importForm.agent;
      importForm.agent = agentEl.value;
      const detected = importDetectedPaths[importForm.agent];
      const current = fileEl.value.trim();
      // Replace the field only when empty or still holding the previous
      // agent's auto-filled path; never clobber text the user typed.
      if (detected && (!current || current === importDetectedPaths[prev])) {
        fileEl.value = detected;
        importForm.file = detected;
      }
    });
  }
  if (fileEl) {
    fileEl.addEventListener("input", function () {
      importForm.file = fileEl.value;
    });
  }
  // Prefill the config path from the read-only agent detection list so the
  // preview works without hunting for the file. Never overwrites typed input.
  api("/api/v1/agents").then(function (data) {
    importDetectedPaths = {};
    (data.agents || []).forEach(function (a) {
      const inst = (a.installations || [])[0];
      if (inst && inst.config_paths && inst.config_paths.length) {
        importDetectedPaths[a.id] = inst.config_paths[0];
      }
    });
    const detected = importDetectedPaths[importForm.agent];
    if (detected && fileEl && !fileEl.value.trim()) {
      fileEl.value = detected;
      importForm.file = detected;
    }
  }).catch(function () {});

  const resultEl = () => document.getElementById("import-result");
  if (importPreview) renderImportPreview();

  document.getElementById("import-preview-btn").addEventListener("click", async function () {
    const agent = document.getElementById("import-agent").value;
    const file = document.getElementById("import-file").value.trim();
    importForm.agent = agent;
    importForm.file = file;
    if (!file) {
      await umrAlert("Enter a config file path.");
      return;
    }
    loading("import plan");
    try {
      const data = await api("/api/v1/import/plan", { body: { agent: agent, config_file: file } });
      importPreview = { agent: agent, config_file: file, proposal: data };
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
      if (!await umrConfirm(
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
export { importDetectedPaths, importForm, importLocalData, importLocalError, importPreview, loadImportLocalDiscovery, renderImportLocalDiscovery, showImport };
