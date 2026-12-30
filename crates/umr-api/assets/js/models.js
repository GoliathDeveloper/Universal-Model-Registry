import { PROVENANCE_VALUES, api, badge, caches, checkboxField, errHtml, esc, field, findById, loading, openModal, pageHeader, parseList, readForm, requireValue, rowActions, selectInput, setHtml, setNotice, showError, table, textInput, textareaInput, toast, umrConfirm, view } from "./core.js";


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
    '<div class="field field-wide">' + checkboxField("enabled", "Enabled", m.enabled === undefined ? true : !!m.enabled) + "</div>" +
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
        provenance: v.provenance || null,
        enabled: v.enabled === undefined ? true : !!v.enabled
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
  if (!await umrConfirm(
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

async function setModelEnabled(id, enabled, cb) {
  try {
    await api("/api/v1/models/" + encodeURIComponent(id), {
      method: "PUT", body: { confirm: true, enabled: enabled }
    });
    const m = findById(caches.models, id);
    if (m) m.enabled = enabled;
    toast("Model <code>" + esc(id) + "</code> " + (enabled ? "enabled" : "disabled") + ".", "ok");
  } catch (err) {
    if (cb) cb.checked = !enabled;
    toast("Could not update model: " + errHtml(err), "err");
  }
}

async function showModels() {
  loading("models");
  try {
    const data = await api("/api/v1/models");
    caches.models = data.models || [];
    const rows = caches.models.map(function (m) {
      const enabled = m.enabled !== false;
      return [
        '<label class="check-field" title="Enable or disable this model for the gateway">' +
          '<input type="checkbox" class="model-enabled-cb" data-id="' + esc(m.id) + '"' +
          (enabled ? " checked" : "") + "></label>",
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
      table(["Enabled", "ID", "Name", "Publisher", "Tags", "Provenance", ""], rows) + "</div>");
    const addBtn = document.getElementById("add-model-btn");
    if (addBtn) addBtn.addEventListener("click", function () { openModelModal(null); });
    view.querySelectorAll(".model-enabled-cb").forEach(function (cb) {
      cb.addEventListener("change", function () {
        setModelEnabled(cb.getAttribute("data-id"), cb.checked, cb);
      });
    });
    view.querySelectorAll("[data-edit-model]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        const m = findById(caches.models, btn.getAttribute("data-edit-model"));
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
export { deleteModel, openModelModal, setModelEnabled, showModels };
