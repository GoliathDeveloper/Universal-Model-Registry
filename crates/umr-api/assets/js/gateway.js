import { api, badge, esc, field, loading, pageHeader, setHtml, showError, umrAlert, umrConfirm } from "./core.js";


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
  const external = status.managed === "external";
  let html = pageHeader("Gateway", "Loopback OpenAI-compatible inference gateway");
  if (notice) html += notice;
  html += '<div class="card">';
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
}
export { renderGateway, showGateway };
