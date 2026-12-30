import { api, badge, esc, field, list, loading, pageHeader, setHtml, table, umrAlert, umrConfirm } from "./core.js";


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
      await umrAlert("Enter the agent config path.");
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
      await umrAlert("Enter the agent config path.");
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
        if (!await umrConfirm(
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
      if (!await umrConfirm(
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
export { showSync, syncBackups, syncPreview };
