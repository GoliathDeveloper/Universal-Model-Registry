import { api, badge, caches, errHtml, esc, field, findById, loading, openModal, pageHeader, readForm, requireValue, rowActions, selectInput, setHtml, setNotice, showError, table, textInput, textareaInput, toast, umrConfirm, view } from "./core.js";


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
  if (!await umrConfirm(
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
    caches.profiles = data.profiles || [];
    const rows = caches.profiles.map(function (p) {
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
        const p = findById(caches.profiles, btn.getAttribute("data-edit-profile"));
        if (p) openProfileModal(p);
      });
    });
    view.querySelectorAll("[data-del-profile]").forEach(function (btn) {
      btn.addEventListener("click", function () { deleteProfile(btn.getAttribute("data-del-profile")); });
    });
    view.querySelectorAll("[data-use-profile]").forEach(function (btn) {
      btn.addEventListener("click", async function () {
        const id = btn.getAttribute("data-use-profile");
        if (!await umrConfirm('Set default profile to "' + id + '"?')) return;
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
export { deleteProfile, openProfileModal, showProfiles };
