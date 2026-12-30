// Remote-access API key management (Settings → Remote Access).
//
// Keys are stored hashed in `~/.config/umr/remote-keys.json`; the plaintext
// token is returned once at creation. Scope:
//   * gateway — `/v1/models` + `/v1/chat/completions` only, restricted to the
//     allowed deployment ids (none selected = all deployments);
//   * admin   — management API (`/api/v1/*`) + gateway, unrestricted.
// Loopback access needs no token; remote exposure (`--allow-remote`) requires
// one of these keys.

import {
  api,
  badge,
  errHtml,
  esc,
  field,
  openModal,
  readForm,
  requireValue,
  selectInput,
  table,
  textInput,
  toast,
  umrConfirm
} from "./core.js";
import { settingsRow, settingsSection, settingsState } from "./settings-core.js";
import { renderSettings, showSettings } from "./settings-view.js";

const UI_TOKEN_KEY = "umr_api_token";

function storedUiToken() {
  try {
    return window.localStorage.getItem(UI_TOKEN_KEY) || "";
  } catch (_) {
    return "";
  }
}

function formatUnix(sec) {
  if (!sec) return "—";
  try {
    return new Date(sec * 1000).toLocaleString();
  } catch (_) {
    return String(sec);
  }
}

function renderRemoteAccessPane() {
  const kd = settingsState.remoteKeys;
  const err = settingsState.remoteKeysError;
  const tokenSet = !!storedUiToken();

  let html = settingsSection("Remote access",
    settingsRow(
      "Default binding",
      "Loopback only (127.0.0.1). Remote exposure needs --allow-remote plus API keys; UMR refuses a remote bind without keys.",
      '<span class="settings-row-value"><code>127.0.0.1</code></span>'
    ) +
    settingsRow(
      "Key scopes",
      "gateway = /v1/models + /v1/chat/completions only, restricted to allowed deployments (empty = all). admin = management API (/api/v1/*) + gateway.",
      '<span class="settings-row-value">See keys below</span>'
    )
  );

  html += settingsSection("Browser access token",
    settingsRow(
      "Token for this browser",
      tokenSet
        ? "A token is saved in this browser and sent as Authorization: Bearer on API calls."
        : "No token saved. Required when the UMR API is bound remotely; not needed on loopback.",
      '<span class="settings-row-value">' +
        '<input id="remote-ui-token" class="settings-input" type="password" placeholder="' +
        (tokenSet ? "token saved" : "paste an admin key token") +
        '" aria-label="Browser access token"> ' +
        '<button id="remote-ui-token-save" class="btn btn-sm">Save token</button> ' +
        '<button id="remote-ui-token-clear" class="btn btn-sm">Clear</button>' +
        "</span>"
    )
  );

  let body;
  if (err) {
    body = '<div class="notice notice-warn">Could not load remote-access keys: ' + errHtml(err) + "</div>";
  } else if (!kd) {
    body = '<p class="empty">No key data loaded yet.</p>';
  } else {
    const keys = kd.keys || [];
    if (!keys.length) {
      body = '<p class="empty">No remote-access keys yet. Create one to allow remote clients or a remote browser.</p>';
    } else {
      body = table(
        ["Label", "Scope", "Allowed deployments", "Created", ""],
        keys.map(function (k) {
          const allow = Array.isArray(k.allow) && k.allow.length
            ? k.allow.map(function (d) { return "<code>" + esc(d) + "</code>"; }).join(", ")
            : '<span class="state">all deployments</span>';
          return [
            esc(k.label) + ' <span class="mono">' + esc(k.id) + "</span>",
            badge(k.scope, k.scope === "admin" ? "info" : "muted"),
            allow,
            esc(formatUnix(k.created_at)),
            '<button class="btn btn-sm btn-danger" data-revoke-remote-key="' + esc(k.id) + '">Revoke</button>'
          ];
        })
      );
    }
    body += '<div class="row" style="margin-top:10px"><button id="remote-create-key-btn" class="btn btn-primary btn-sm">Create API key</button></div>';
  }
  html += settingsSection("API keys", body);
  return html;
}

function openCreateKeyModal() {
  const deployments = (settingsState.deployments || []).map(function (d) {
    return d.id || d;
  });
  const html =
    '<p class="field-help">Create a remote-access key. The token is shown <strong>once</strong> after creation — store it safely.</p>' +
    '<div class="form-grid">' +
    field("label", "Label", textInput("label", "", { placeholder: "laptop / phone" })) +
    field("scope", "Scope", selectInput("scope", [
      { value: "gateway", label: "gateway — inference endpoints only" },
      { value: "admin", label: "admin — management API + gateway" }
    ], "gateway")) +
    "</div>" +
    '<div class="field field-wide"><label>Allowed deployments (gateway keys; leave all unchecked for all deployments)</label>' +
    (deployments.length
      ? deployments.map(function (id) {
          return '<label class="check-field"><input type="checkbox" class="remote-allow-cb" value="' +
            esc(id) + '"> <span><code>' + esc(id) + "</code></span></label>";
        }).join("")
      : '<p class="empty">No deployments found.</p>') +
    "</div>";

  openModal({
    title: "Create API key",
    html: html,
    submitLabel: "Create key",
    onSave: async function (form) {
      const v = readForm(form);
      const label = requireValue(v.label, "Label");
      const scope = v.scope || "gateway";
      const body = { confirm: true, label: label, scope: scope };
      if (scope === "gateway") {
        const selected = Array.from(form.querySelectorAll(".remote-allow-cb"))
          .filter(function (cb) { return cb.checked; })
          .map(function (cb) { return cb.value; });
        if (selected.length) body.allow = selected;
      }
      const res = await api("/api/v1/remote-keys", { body: body });
      await showSettings();
      settingsState.paneNotice = {
        kind: "ok",
        html:
          "Key <code>" + esc(res.key.id) + "</code> created. Copy the token now — it is shown only once:<br>" +
          '<code class="remote-token">' + esc(res.token) + "</code>"
      };
      renderSettings();
    }
  });
}

function wireRemoteAccessPane(pane) {
  const saveBtn = pane.querySelector("#remote-ui-token-save");
  if (saveBtn) {
    saveBtn.addEventListener("click", function () {
      const input = pane.querySelector("#remote-ui-token");
      const token = input ? (input.value || "").trim() : "";
      if (!token) {
        toast("Paste a token first.", "err");
        return;
      }
      try {
        window.localStorage.setItem(UI_TOKEN_KEY, token);
      } catch (_) {}
      toast("Access token saved for this browser.", "ok");
      showSettings();
    });
  }
  const clearBtn = pane.querySelector("#remote-ui-token-clear");
  if (clearBtn) {
    clearBtn.addEventListener("click", function () {
      try {
        window.localStorage.removeItem(UI_TOKEN_KEY);
      } catch (_) {}
      toast("Access token cleared.", "ok");
      showSettings();
    });
  }
  const createBtn = pane.querySelector("#remote-create-key-btn");
  if (createBtn) createBtn.addEventListener("click", openCreateKeyModal);
  pane.querySelectorAll("[data-revoke-remote-key]").forEach(function (btn) {
    btn.addEventListener("click", async function () {
      const id = btn.getAttribute("data-revoke-remote-key");
      if (!await umrConfirm("Revoke API key " + id + "?\n\nAny client using it will be rejected immediately.")) return;
      try {
        await api("/api/v1/remote-keys/" + encodeURIComponent(id), {
          method: "DELETE",
          body: { confirm: true }
        });
        toast("Key " + id + " revoked.", "ok");
      } catch (err) {
        toast("Could not revoke key: " + errHtml(err), "err");
      }
      showSettings();
    });
  });
}

export { renderRemoteAccessPane, wireRemoteAccessPane };
