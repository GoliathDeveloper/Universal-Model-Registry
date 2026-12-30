import { ALL_PROTOCOLS, CAP_FIELDS, CAP_LABELS, TRI_STATES, api, badge, caches, checkboxField, errHtml, esc, field, findById, loading, openModal, pageHeader, parseJsonInput, parseOptionalInt, parseOptionalNumber, readForm, requireValue, rowActions, selectInput, setHtml, setNotice, showError, table, textInput, textareaInput, toast, umrConfirm, view } from "./core.js";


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
  if (!await umrConfirm(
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
    caches.deployments = data.deployments || [];
    const rows = caches.deployments.map(function (d) {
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
        const d = findById(caches.deployments, btn.getAttribute("data-edit-deployment"));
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
export { deleteDeployment, openDeploymentModal, showDeployments };
