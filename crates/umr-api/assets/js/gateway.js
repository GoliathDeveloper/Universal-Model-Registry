import { api, badge, esc, loading, pageHeader, setHtml, showError, umrAlert, umrConfirm } from "./core.js";


async function showGateway(notice, queryResult) {
  loading("gateway");
  try {
    const results = await Promise.allSettled([
      api("/api/v1/gateway/status"),
      api("/api/v1/settings"),
      api("/api/v1/arcadedb/status")
    ]);
    if (results[0].status !== "fulfilled") throw results[0].reason;
    const status = results[0].value;
    const settingsRes = results[1].status === "fulfilled" ? results[1].value : null;
    const arcade = results[2].status === "fulfilled" ? results[2].value : null;
    const arcadeError = results[2].status === "rejected" ? results[2].reason : null;
    renderGateway(status, arcade, arcadeError, settingsRes, notice, queryResult);
  } catch (err) {
    showError(err);
  }
}

function arcadeStateBadge(state) {
  if (state === "ok") return badge("OK", "ok");
  if (state === "disabled") return badge("Disabled", "muted");
  return badge(String(state || "unknown").replace(/_/g, " "), "warn");
}

function renderArcadeStatus(arcade) {
  if (!arcade) return '<p class="state">ArcadeDB status unavailable.</p>';
  let out = '<p>Status: ' + arcadeStateBadge(arcade.state) + "</p>";
  out += "<p>Database: <code>" + esc(arcade.database || "") + "</code> · Base URL: <code>" +
    esc(arcade.base_url || "") + "</code></p>";
  if (arcade.server_version) {
    out += '<p class="state">Server: ' + esc(arcade.server_version) + "</p>";
  }
  if (arcade.schema_version !== undefined && arcade.schema_version !== null) {
    out += '<p class="state">Schema version: ' + esc(String(arcade.schema_version)) + "</p>";
  }
  if (arcade.counts && typeof arcade.counts === "object") {
    out += '<p class="state">Counts: trajectories=' + esc(String(arcade.counts.trajectories ?? 0)) +
      " steps=" + esc(String(arcade.counts.steps ?? 0)) +
      " sources=" + esc(String(arcade.counts.sources ?? 0)) + "</p>";
  }
  if (arcade.message) out += '<p class="state">' + esc(arcade.message) + "</p>";
  return out;
}

function renderArcadeSettings(settingsRes) {
  const cfg = settingsRes && settingsRes.settings && settingsRes.settings.arcadedb
    ? settingsRes.settings.arcadedb
    : {};
  const timeouts = cfg.timeouts && typeof cfg.timeouts === "object" ? cfg.timeouts : {};
  const enabled = !!cfg.enabled;
  return (
    '<div class="row">' +
    '<div class="field"><label for="arcadedb-enabled">Enabled</label>' +
    '<input id="arcadedb-enabled" type="checkbox"' + (enabled ? " checked" : "") + "></div>" +
    '<div class="field"><label for="arcadedb-database">Database</label>' +
    '<input id="arcadedb-database" type="text" value="' + esc(cfg.database || "umr_experience") + '"></div>' +
    '<div class="field"><label for="arcadedb-username">Username</label>' +
    '<input id="arcadedb-username" type="text" value="' + esc(cfg.username || "root") + '"></div>' +
    "</div>" +
    '<div class="row">' +
    '<div class="field"><label for="arcadedb-base-url">Base URL (loopback only)</label>' +
    '<input id="arcadedb-base-url" type="text" value="' +
    esc(cfg.base_url || "http://127.0.0.1:2480") + '"></div>' +
    '<div class="field"><label for="arcadedb-password-ref">Password SecretRef</label>' +
    '<input id="arcadedb-password-ref" type="text" value="' +
    esc(cfg.password_ref || "keychain:umr/arcadedb") + '" placeholder="keychain:umr/arcadedb"></div>' +
    "</div>" +
    '<div class="row">' +
    '<div class="field"><label for="arcadedb-health-ms">Health ms</label>' +
    '<input id="arcadedb-health-ms" type="number" min="500" max="5000" value="' +
    esc(String(timeouts.health_ms ?? 2000)) + '"></div>' +
    '<div class="field"><label for="arcadedb-query-ms">Query ms</label>' +
    '<input id="arcadedb-query-ms" type="number" min="100" max="1000" value="' +
    esc(String(timeouts.query_ms ?? 250)) + '"></div>' +
    '<div class="field"><label for="arcadedb-batch-ms">Batch ms</label>' +
    '<input id="arcadedb-batch-ms" type="number" min="10000" max="120000" value="' +
    esc(String(timeouts.batch_ms ?? 30000)) + '"></div>' +
    '<div class="field"><label for="arcadedb-max-conn">Max connections</label>' +
    '<input id="arcadedb-max-conn" type="number" min="1" max="16" value="' +
    esc(String(cfg.max_connections ?? 4)) + '"></div>' +
    "</div>" +
    '<div class="row"><button id="arcadedb-save-btn" class="btn btn-primary">Save ArcadeDB settings…</button></div>' +
    '<p class="state">Password is stored via the OS credential store / env var referenced by SecretRef ' +
    "(use <code>umr secret add keychain umr/arcadedb --from-env VAR</code>); literal passwords are never saved.</p>"
  );
}

function renderArcadeActions(arcade) {
  const enabled = !!(arcade && arcade.state !== "disabled");
  if (!enabled) {
    return '<p class="state">Enable ArcadeDB above and save settings to migrate, import, or query.</p>';
  }
  return (
    '<div class="row">' +
    '<button id="arcadedb-migrate-btn" class="btn">Migrate schema…</button>' +
    '<button id="arcadedb-create-migrate-btn" class="btn">Create DB &amp; migrate…</button>' +
    "</div>" +
    '<div class="field"><label for="arcadedb-import-paths">Import paths (one per line)</label>' +
    '<textarea id="arcadedb-import-paths" rows="2" placeholder="/path/to/trajectories.jsonl"></textarea></div>' +
    '<div class="row">' +
    '<label><input id="arcadedb-confirm-unredacted" type="checkbox"> input may be unredacted (confirm)</label>' +
    '<button id="arcadedb-import-btn" class="btn">Import…</button>' +
    "</div>" +
    '<div class="row">' +
    '<div class="field"><label for="arcadedb-query-text">Query</label>' +
    '<input id="arcadedb-query-text" type="text" placeholder="fix flaky integration test"></div>' +
    '<div class="field"><label for="arcadedb-query-limit">Limit</label>' +
    '<input id="arcadedb-query-limit" type="number" min="1" max="100" value="10"></div>' +
    '<button id="arcadedb-query-btn" class="btn btn-primary">Query</button>' +
    "</div>" +
    '<div id="arcadedb-query-results"></div>'
  );
}

function renderQueryResults(queryResult) {
  if (!queryResult) return "";
  const res = queryResult.response;
  if (res.timed_out) {
    return '<div class="notice notice-warn">Query timed out after ' +
      esc(String(res.elapsed_ms || 0)) + " ms (no results returned).</div>";
  }
  if (!res.results || !res.results.length) {
    return '<p class="state">No matches for <code>' + esc(queryResult.query) + "</code>.</p>";
  }
  let html = '<p class="state">' + esc(String(res.results.length)) + " result(s) in " +
    esc(String(res.elapsed_ms || 0)) + " ms</p>";
  html += '<div class="table-wrap"><table class="table"><thead><tr>' +
    "<th>Score</th><th>Kind</th><th>ID</th><th>BM25</th><th>Family</th>" +
    "<th>Outcome</th><th>Recency</th><th>Source / License</th><th>Snippet</th>" +
    "</tr></thead><tbody>";
  res.results.forEach(function (item) {
    const c = item.components || {};
    html += "<tr>" +
      "<td>" + esc((Number(item.score) || 0).toFixed(4)) + "</td>" +
      "<td>" + esc(item.kind || "") + "</td>" +
      "<td><code>" + esc(item.id || "") + "</code></td>" +
      "<td>" + esc((Number(c.bm25_rel) || 0).toFixed(3)) + "</td>" +
      "<td>" + esc((Number(c.family_match) || 0).toFixed(1)) + "</td>" +
      "<td>" + esc((Number(c.outcome_weight) || 0).toFixed(1)) + "</td>" +
      "<td>" + esc((Number(c.recency_decay) || 0).toFixed(2)) + "</td>" +
      "<td>" + esc(item.source_id || "—") +
      (item.license ? " <span class=\"state\">(" + esc(item.license) + ")</span>" : "") + "</td>" +
      "<td>" + esc(item.snippet || "") + "</td>" +
      "</tr>";
  });
  html += "</tbody></table></div>";
  return html;
}

function renderGateway(status, arcade, arcadeError, settingsRes, notice, queryResult) {
  const running = !!status.running;
  const external = status.managed === "external";
  let html = pageHeader("Gateway", "Loopback OpenAI-compatible inference gateway and ArcadeDB memory backend");
  if (notice) html += notice;
  html += '<div class="card">';
  html += "<h3>Inference gateway</h3>";
  html += "<p>Status: " +
    (running
      ? badge(external ? "Running (background service)" : "Running", "ok")
      : badge("Stopped", "muted")) + "</p>";
  if (running && status.url) {
    const base = String(status.url).replace(/\/$/, "");
    const modelsUrl = base + "/v1/models";
    html +=
      "<p>URL: <code>" + esc(base + "/") + "</code> " +
      '· <a href="' + esc(modelsUrl) + '" target="_blank" rel="noopener">/v1/models</a></p>';
    if (external) {
      html +=
        '<p class="state">Running as an external background service (launchd/systemd). It keeps serving coding agents when the app restarts; manage or stop it via the installed service unit.</p>';
    } else {
      html +=
        '<p class="state">Loopback only (127.0.0.1). Stop the gateway when you no longer need it.</p>' +
        '<div class="row"><button id="gateway-stop-btn" class="btn btn-danger">Stop gateway…</button></div>';
    }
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

  html += '<div class="card" id="arcadedb-card">';
  html += "<h3>ArcadeDB memory backend</h3>";
  if (arcadeError) {
    html += '<div class="notice notice-warn">ArcadeDB status unavailable: ' + esc(arcadeError.message || String(arcadeError)) + "</div>";
  } else {
    html += renderArcadeStatus(arcade);
  }
  if (settingsRes) {
    html += '<h4>Connection settings</h4>' + renderArcadeSettings(settingsRes);
  }
  html += renderArcadeActions(arcade);
  html += renderQueryResults(queryResult);
  html += "</div>";
  setHtml(html);

  const startBtn = document.getElementById("gateway-start-btn");
  if (startBtn) {
    startBtn.addEventListener("click", async function () {
      const portInput = document.getElementById("gateway-port");
      const raw = portInput ? portInput.value.trim() : "8765";
      const port = raw === "" ? 8765 : Number(raw);
      if (!Number.isInteger(port) || port < 0 || port > 65535) {
        await umrAlert("Port must be an integer between 0 and 65535 (0 chooses a free port).");
        return;
      }
      const target = port === 0 ? "an OS-chosen loopback port" : "127.0.0.1:" + port;
      if (!await umrConfirm("Start the inference gateway on " + target + "?")) return;
      startBtn.disabled = true;
      try {
        const res = await api("/api/v1/gateway/start", {
          body: { port: port, confirm: true }
        });
        const already = res.already_running
          ? (res.managed === "external" ? " (already running as a background service)" : " (was already running)")
          : "";
        await showGateway(
          '<div class="notice notice-ok">Gateway started at <code>' + esc(res.url) + "</code>" +
          already + ".</div>"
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
      if (!await umrConfirm("Stop the inference gateway? In-flight requests may finish.")) return;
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

  const saveBtn = document.getElementById("arcadedb-save-btn");
  if (saveBtn) {
    saveBtn.addEventListener("click", async function () {
      const enabled = !!document.getElementById("arcadedb-enabled").checked;
      const base_url = document.getElementById("arcadedb-base-url").value.trim();
      const database = document.getElementById("arcadedb-database").value.trim();
      const username = document.getElementById("arcadedb-username").value.trim();
      const password_ref = document.getElementById("arcadedb-password-ref").value.trim();
      const health_ms = Number(document.getElementById("arcadedb-health-ms").value);
      const query_ms = Number(document.getElementById("arcadedb-query-ms").value);
      const batch_ms = Number(document.getElementById("arcadedb-batch-ms").value);
      const max_connections = Number(document.getElementById("arcadedb-max-conn").value);
      if (![health_ms, query_ms, batch_ms, max_connections].every(Number.isInteger)) {
        await umrAlert("Timeouts and max connections must be integers.");
        return;
      }
      if (!await umrConfirm("Save ArcadeDB connection settings?")) return;
      saveBtn.disabled = true;
      try {
        await api("/api/v1/settings", {
          method: "PUT",
          body: {
            confirm: true,
            arcadedb: {
              enabled: enabled,
              base_url: base_url,
              database: database,
              username: username,
              password_ref: password_ref,
              timeouts: { health_ms: health_ms, query_ms: query_ms, batch_ms: batch_ms },
              max_connections: max_connections
            }
          }
        });
        await showGateway('<div class="notice notice-ok">ArcadeDB settings saved.</div>');
      } catch (err) {
        await showGateway('<div class="notice notice-err">Could not save ArcadeDB settings: ' + esc(err.message) + "</div>");
      }
    });
  }

  async function runMigrate(createDb, btn) {
    const text = createDb
      ? "Create the ArcadeDB database if missing and run schema migrations?"
      : "Run ArcadeDB schema migrations?";
    if (!await umrConfirm(text)) return;
    btn.disabled = true;
    try {
      const res = await api("/api/v1/memory/migrate", {
        body: { confirm: true, create_db: createDb }
      });
      await showGateway(
        '<div class="notice notice-ok">Migrated to schema version ' + esc(String(res.schema_version)) +
        " (already_current=" + esc(String(res.already_current)) + ", created_database=" +
        esc(String(res.created_database)) + ", sources_seeded=" + esc(String(res.sources_seeded)) + ").</div>"
      );
    } catch (err) {
      await showGateway('<div class="notice notice-err">Migration failed: ' + esc(err.message) + "</div>");
    }
  }
  const migrateBtn = document.getElementById("arcadedb-migrate-btn");
  if (migrateBtn) migrateBtn.addEventListener("click", function () { runMigrate(false, migrateBtn); });
  const createMigrateBtn = document.getElementById("arcadedb-create-migrate-btn");
  if (createMigrateBtn) createMigrateBtn.addEventListener("click", function () { runMigrate(true, createMigrateBtn); });

  const importBtn = document.getElementById("arcadedb-import-btn");
  if (importBtn) {
    importBtn.addEventListener("click", async function () {
      const raw = document.getElementById("arcadedb-import-paths").value;
      const paths = raw.split(/[\n,]+/).map(function (s) { return s.trim(); }).filter(Boolean);
      if (!paths.length) {
        await umrAlert("Enter at least one import path.");
        return;
      }
      if (!await umrConfirm("Import " + paths.length + " path(s) into ArcadeDB?")) return;
      const confirmUnredacted = !!document.getElementById("arcadedb-confirm-unredacted").checked;
      importBtn.disabled = true;
      try {
        const res = await api("/api/v1/memory/import", {
          body: {
            confirm: true,
            paths: paths,
            confirm_unredacted: confirmUnredacted,
            auto_migrate: true
          }
        });
        const warn = res.errors && res.errors.length
          ? " Errors: " + res.errors.slice(0, 3).join(" | ")
          : "";
        await showGateway(
          '<div class="notice ' + (res.failed ? "notice-warn" : "notice-ok") + '">' +
          "Import: files=" + esc(String(res.files)) + " trajectories=" + esc(String(res.trajectories)) +
          " inserted=" + esc(String(res.inserted)) + " updated=" + esc(String(res.updated)) +
          " skipped=" + esc(String(res.skipped)) + " failed=" + esc(String(res.failed)) +
          esc(warn) + "</div>"
        );
      } catch (err) {
        await showGateway('<div class="notice notice-err">Import failed: ' + esc(err.message) + "</div>");
      }
    });
  }

  const queryBtn = document.getElementById("arcadedb-query-btn");
  if (queryBtn) {
    queryBtn.addEventListener("click", async function () {
      const text = document.getElementById("arcadedb-query-text").value.trim();
      const limit = Number(document.getElementById("arcadedb-query-limit").value);
      if (!text) {
        await umrAlert("Enter a query.");
        return;
      }
      if (!Number.isInteger(limit) || limit < 1 || limit > 100) {
        await umrAlert("Limit must be an integer between 1 and 100.");
        return;
      }
      queryBtn.disabled = true;
      try {
        const res = await api("/api/v1/memory/query", { body: { query: text, limit: limit } });
        await showGateway("", { query: text, response: res });
      } catch (err) {
        await showGateway('<div class="notice notice-err">Query failed: ' + esc(err.message) + "</div>");
      }
    });
  }
}
export { renderGateway, showGateway };
