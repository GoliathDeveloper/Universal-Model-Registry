import { badge, esc, field, list, pageHeader, setHtml, table, view } from "./core.js";
import { wireOpenRouterPanel } from "./openrouter-actions.js";
import { orPanelHtml } from "./openrouter-panels.js";
import { USAGE_DIMENSIONS, USAGE_PERIODS, refreshUsageReports, showUsage, usageAsObj, usageCount, usageFmtCacheRate, usageFmtPercent, usageFmtRatio, usageFmtTimestamp, usageHumanize, usageMetrics, usageMoneyHtml, usagePickMoney, usagePickNumber, usagePickRaw, usageRetryNotice, usageState, usageTitleCase } from "./usage-core.js";
import { usageAllowanceCell, usageAllowancePercent, usageAllowanceSummaryHtml, usageAllowanceWindows, usageComparison, usageCompatBoolCell, usageCompatCell, usageCompatStatusKind, usageDocsCell, usageFixedCharges, usageInferredCell, usageIntegrationRows, usageOutcomesCell, usageReportRows, usageRowKey, usageStatusBadge, usageWindowLabel } from "./usage-parts.js";

function usageStatCard(label, valueHtml, subHtml) {
  return (
    '<div class="stat"><div class="label">' + esc(label) + '</div>' +
    '<div class="value value-sm">' + valueHtml + "</div>" +
    (subHtml ? '<div class="stat-sub">' + subHtml + "</div>" : "") +
    "</div>"
  );
}

function usageSummaryHtml(data) {
  const m = usageMetrics(data);
  let sub = "";
  if (m.inputTokens !== null || m.outputTokens !== null) {
    sub = "in " + esc(usageCount(m.inputTokens)) + " · out " + esc(usageCount(m.outputTokens));
  }
  const cards = [
    usageStatCard("Total Tokens", esc(usageCount(m.totalTokens)), sub),
    usageStatCard("Input/Output Ratio", esc(usageFmtRatio(m.ioRatio)), "input / output"),
    usageStatCard("Cache Hit Rate", esc(usageFmtCacheRate(m.cacheHitRate)),
      m.cacheRead !== null ? "cache read " + esc(usageCount(m.cacheRead)) : ""),
    usageStatCard("Requests", esc(usageCount(m.requests)), ""),
    usageStatCard("Actual Spend", usageMoneyHtml(m.actualSpend), "per currency · never mixed"),
    usageStatCard("Estimated Spend", usageMoneyHtml(m.estimatedSpend), "list-price equivalent · not spend"),
    usageStatCard("Allowance Consumption", usageAllowanceSummaryHtml(), "latest windows")
  ];
  let html = '<div class="cards">' + cards.join("") + "</div>";
  if (!m.hasOutcomes) {
    html += '<p class="usage-note">Task outcomes are not recorded for this range, so cost/task and requests/task are omitted rather than inferred.</p>';
  }
  return html;
}

function usageReportsHtml() {
  if (usageState.reportsError) {
    return usageRetryNotice(usageState.reportsError, "Usage reports");
  }
  const rows = usageReportRows(usageState.reports);
  if (!rows.length) {
    return '<p class="empty">No report rows for this dimension and period yet.</p>';
  }
  const bodyRows = rows.map(function (row) {
    const m = usageMetrics(row);
    const tokensCell =
      esc(usageCount(m.inputTokens)) + " / " + esc(usageCount(m.outputTokens)) +
      (m.totalTokens !== null ? '<div class="usage-sub">total ' + esc(usageCount(m.totalTokens)) + "</div>" : "");
    return [
      "<code>" + esc(usageRowKey(row)) + "</code>",
      esc(usageCount(m.requests)),
      tokensCell,
      esc(usageFmtRatio(m.ioRatio)),
      esc(usageFmtCacheRate(m.cacheHitRate)),
      usageMoneyHtml(m.actualSpend),
      usageMoneyHtml(m.estimatedSpend),
      usageAllowanceCell(row),
      usageOutcomesCell(m),
      usageInferredCell(m.costPerTask, "money"),
      usageInferredCell(m.requestsPerTask, "number")
    ];
  });
  return table(
    ["Group", "Requests", "Tokens (in/out)", "I/O ratio", "Cache hit", "Actual spend", "Estimated spend", "Allowance", "Outcomes", "Cost/task", "Requests/task"],
    bodyRows
  );
}

function usageAllowancesHtml() {
  let html = "";
  if (usageState.allowancesError) {
    html += usageRetryNotice(usageState.allowancesError, "Usage allowances");
  } else {
    const windows = usageAllowanceWindows(usageState.allowances);
    if (!windows.length) {
      html += '<p class="empty">No allowance data yet (poll OpenCode Go in the API/CLI).</p>';
    } else {
      html += '<div class="allowance-grid">';
      windows.forEach(function (w, idx) {
        const label = usageWindowLabel(w);
        const provider = String(usagePickRaw(w, ["provider_id", "provider", "billing_provider"]) || "opencode-go");
        const pct = usageAllowancePercent(w);
        const pctClamped = pct === null ? 0 : Math.max(0, Math.min(100, pct));
        const barClass = pct === null ? "" : pctClamped >= 95 ? " pct-err" : pctClamped >= 80 ? " pct-warn" : "";
        const status = usagePickRaw(w, ["status", "rate_limit_status"]);
        const rateStatus = usagePickRaw(w, ["rate_limit_status"]);
        const resetRaw = usagePickRaw(w, ["resets_at", "resetsAt", "reset_at", "resets"]);
        const observedRaw = usagePickRaw(w, ["observed_at", "observedAt"]);
        html += '<div class="allowance-card">' +
          '<div class="allowance-head"><span class="allowance-title">' + esc(label) + "</span>" + badge(provider, "muted") + "</div>" +
          '<div class="allowance-percent">' + (pct === null ? "—" : esc(usageFmtPercent(pct))) +
            '<span class="allowance-sub">consumed</span></div>' +
          '<div class="progress" role="progressbar" aria-valuemin="0" aria-valuemax="100" aria-valuenow="' + esc(String(pctClamped)) + '">' +
            '<div class="progress-bar' + barClass + '" style="width:' + esc(String(pctClamped)) + '%"></div></div>' +
          '<div class="allowance-meta"><span>Resets: ' + esc(usageFmtTimestamp(resetRaw)) + "</span>" +
            '<span>' + (status !== undefined ? usageStatusBadge(status) : "") +
            (rateStatus !== undefined && rateStatus !== status ? " " + usageStatusBadge(rateStatus) : "") + "</span></div>" +
          (observedRaw !== undefined ? '<div class="usage-sub">Observed ' + esc(usageFmtTimestamp(observedRaw)) + "</div>" : "") +
          "</div>";
      });
      html += "</div>";
    }
  }

  const charges = usageFixedCharges();
  if (charges.length) {
    const rows = charges.map(function (c) {
      const provider = usagePickRaw(c, ["provider_id", "provider", "billing_provider"]) || "—";
      const kind = usagePickRaw(c, ["charge_kind", "kind", "label"]) || "—";
      const periodRaw = usagePickRaw(c, ["period_start", "start"]);
      const periodEnd = usagePickRaw(c, ["period_end", "end"]);
      const period = periodRaw !== undefined
        ? esc(String(periodRaw)) + (periodEnd !== undefined ? " – " + esc(String(periodEnd)) : "")
        : esc(usagePickRaw(c, ["period", "billing_period"]) || "—");
      let money;
      if (c.amount_nanos !== undefined || c.nanos !== undefined) {
        money = usageMoneyHtml([{ currency: c.currency || "unspecified", nanos: c.amount_nanos !== undefined ? c.amount_nanos : c.nanos }]);
      } else {
        money = usageMoneyHtml([{ currency: c.currency || c.currency_code || "unspecified", amount: c.amount !== undefined ? c.amount : c.value }]);
      }
      return [
        esc(String(provider)),
        period,
        esc(usageTitleCase(usageHumanize(kind))),
        money,
        esc(String(usagePickRaw(c, ["source", "note"]) || "—"))
      ];
    });
    html += '<div class="card-head" style="margin-top:16px"><h3>Subscription fixed charges</h3>' +
      '<span class="row-status">Recurring plan charges, recorded separately from per-request events</span></div>' +
      table(["Provider", "Period", "Kind", "Amount", "Source"], rows);
  }
  return html;
}

function usageComparisonHtml(cmp) {
  if (!cmp) {
    return '<p class="empty">No Go-vs-OpenRouter comparison data yet. It appears once the API reports a `comparison` object from subscription-allowance (OpenCode Go) and pay-as-you-go (OpenRouter) usage.</p>';
  }
  const sides = usageAsObj(cmp.sides);
  const go = usageAsObj(usagePickRaw(cmp, ["opencode_go", "go", "subscription"]) !== undefined
    ? usagePickRaw(cmp, ["opencode_go", "go", "subscription"])
    : usagePickRaw(sides, ["opencode_go", "go", "subscription"]));
  const or = usageAsObj(usagePickRaw(cmp, ["openrouter", "payg", "openrouter_payg"]) !== undefined
    ? usagePickRaw(cmp, ["openrouter", "payg", "openrouter_payg"])
    : usagePickRaw(sides, ["openrouter", "payg", "openrouter_payg"]));
  const comb = usageAsObj(usagePickRaw(cmp, ["combined", "total"]) !== undefined
    ? usagePickRaw(cmp, ["combined", "total"])
    : usagePickRaw(sides, ["combined", "total"]));

  const goRequests = usagePickNumber(go, ["requests", "request_count"]);
  const goAllowanceRaw = usagePickRaw(go, ["allowance_percent", "percent_consumed", "allowance_consumed", "allowance_consumption", "percent"]);
  let goAllowance = "—";
  if (typeof goAllowanceRaw === "number" || typeof goAllowanceRaw === "string") {
    const n = Number(goAllowanceRaw);
    goAllowance = isFinite(n) ? esc(usageFmtPercent(n)) : esc(String(goAllowanceRaw));
  } else if (goAllowanceRaw && typeof goAllowanceRaw === "object") {
    const pct = usagePickNumber(goAllowanceRaw, ["percent_consumed", "percent", "used_percent"]);
    if (pct !== null) goAllowance = esc(usageFmtPercent(pct));
    else goAllowance = usageMoneyHtml(goAllowanceRaw);
  }
  const goEquiv = usageMoneyHtml(usagePickMoney(go, ["equivalent_list_value", "estimated_list_value", "allowance_cost_equiv", "list_value", "equivalent_value", "estimated_spend"]));
  const goFixed = usageMoneyHtml(usagePickMoney(go, ["fixed_charges", "fixed_charge", "fixed", "fixed_cost"]));

  const orRequests = usagePickNumber(or, ["requests", "request_count"]);
  const orActual = usageMoneyHtml(usagePickMoney(or, ["actual_spend", "actual_cost", "spend", "actual", "actual_cost_nanos"]));

  const combRequests = usagePickNumber(comb, ["requests", "request_count"]);
  const combFixed = usageMoneyHtml(usagePickMoney(comb, ["fixed_charges", "fixed_charge", "fixed", "fixed_cost"]));
  const combActual = usageMoneyHtml(usagePickMoney(comb, ["actual_spend", "actual_cost", "actual", "actual_cost_nanos"]));
  const combTotal = usageMoneyHtml(usagePickMoney(comb, ["total_spend", "total", "actual_plus_fixed", "combined_total"]));

  const rows = [
    ["Requests", esc(usageCount(goRequests)), esc(usageCount(orRequests)), esc(usageCount(combRequests))],
    ["Allowance consumed", goAllowance, "—", "—"],
    ["Equivalent list value <span class=\"tag-inferred\">inferred</span>", goEquiv, "—", "—"],
    ["Fixed charge", goFixed, "—", combFixed],
    ["Actual spend", "—", orActual, combActual],
    ['Total spend <span class="usage-sub" style="display:inline">(actual + fixed; estimates excluded)</span>', "—", "—", combTotal]
  ];

  let html =
    '<div class="table-scroll"><table><thead><tr>' +
    "<th>Metric</th><th>OpenCode Go (subscription)</th><th>OpenRouter (PAYG)</th><th>Combined</th>" +
    "</tr></thead><tbody>" +
    rows.map(function (r) {
      return "<tr><td>" + r[0] + "</td><td>" + r[1] + "</td><td>" + r[2] + "</td><td>" + r[3] + "</td></tr>";
    }).join("") +
    "</tbody></table></div>";

  html += '<p class="usage-note"><strong>No double count:</strong> each request belongs to exactly one billing side (Go allowance or OpenRouter PAYG). ' +
    "Combined total spend is actual pay-as-you-go spend + subscription fixed charges per currency; estimates and allowance-equivalent list value are excluded and never mixed across currencies.</p>";

  let warningRaw = usagePickRaw(cmp, ["mixed_usage_warning", "warning"]);
  if (warningRaw === undefined) {
    const mixed = cmp.mixed_usage;
    if (typeof mixed === "string") warningRaw = mixed;
    else if (mixed && typeof mixed === "object") {
      warningRaw = usagePickRaw(mixed, ["warning", "message", "note"]) || (mixed.flagged === true || mixed.present === true || mixed.detected === true ? true : undefined);
    }
  }
  let warning = "";
  if (warningRaw === true) {
    warning = "Mixed usage detected: the same session contains both Go allowance and OpenRouter PAYG requests; they are kept separate, never summed into one cost.";
  } else if (typeof warningRaw === "string") {
    warning = warningRaw;
  }
  if (warning) {
    html += '<div class="notice notice-warn">' + esc(warning) + "</div>";
  }
  return html;
}

function usageIntegrationsHtml() {
  if (usageState.integrationsError) {
    return usageRetryNotice(usageState.integrationsError, "Usage integrations");
  }
  const rows = usageIntegrationRows(usageState.integrations);
  if (!rows.length) {
    return '<p class="empty">No integration compatibility records yet.</p>';
  }
  const bodyRows = rows.map(function (r) {
    const agent = usagePickRaw(r, ["agent", "agent_id", "display_name", "name", "id"]) || "—";
    const vendor = usagePickRaw(r, ["vendor", "agent_vendor", "company"]) || "—";
    const method = usagePickRaw(r, ["method", "integration_methods", "methods"]);
    const os = usagePickRaw(r, ["os", "supported_os", "operating_systems"]);
    const versions = usagePickRaw(r, ["versions", "supported_versions", "agent_versions"]);
    const telemetry = usagePickRaw(r, ["telemetry_fields", "capabilities", "capability_summary"]);
    const subagent = usagePickRaw(r, ["subagent", "subagent_support", "subagents"]);
    const providerFlex = usagePickRaw(r, ["provider_flexibility", "provider_independence", "provider_flexible"]);
    const localModels = usagePickRaw(r, ["local_models", "local_model_support", "supports_local_models"]);
    const status = usagePickRaw(r, ["status", "integration_status"]) || "Planned";
    const lastVerified = usagePickRaw(r, ["last_verified", "last_verified_at", "verified_at"]);
    const docs = usagePickRaw(r, ["docs", "docs_links", "documentation", "links"]);
    return [
      "<code>" + esc(String(agent)) + "</code>",
      esc(String(vendor)),
      usageCompatCell(method),
      usageCompatCell(os),
      usageCompatCell(versions),
      usageCompatCell(telemetry),
      usageCompatBoolCell(subagent),
      usageCompatBoolCell(providerFlex),
      usageCompatBoolCell(localModels),
      '<span class="compat-status-cell">' + badge(usageTitleCase(String(status)), usageCompatStatusKind(status)) + "</span>",
      esc(usageFmtTimestamp(lastVerified)),
      usageDocsCell(docs)
    ];
  });
  return table(
    ["Agent", "Vendor", "Method", "OS", "Versions", "Telemetry fields", "Subagent", "Provider flexibility", "Local models", "Status", "Last verified", "Docs"],
    bodyRows
  );
}

function usageFilterSelect(id, label, options, current) {
  return (
    '<div class="field"><label for="' + esc(id) + '">' + esc(label) + "</label>" +
    '<select id="' + esc(id) + '" class="settings-input" aria-label="' + esc(label) + '">' +
    options.map(function (o) {
      return '<option value="' + esc(o.value) + '"' + (o.value === current ? " selected" : "") + ">" + esc(o.label) + "</option>";
    }).join("") +
    "</select></div>"
  );
}

function renderUsage() {
  let html = pageHeader(
    "Usage",
    "Usage ledger, reports, allowance consumption, and provider economics",
    '<button id="usage-refresh-btn" class="btn btn-sm"' + (usageState.loading ? " disabled" : "") + ">" +
      (usageState.loading ? "Refreshing…" : "Refresh") + "</button>"
  );

  // Summary
  html += '<div class="card"><div class="card-head"><h3>Summary</h3>' +
    '<span class="row-status">Recorded facts · per-currency maps are never mixed</span></div>';
  if (usageState.summaryError) {
    html += usageRetryNotice(usageState.summaryError, "Usage telemetry");
  } else if (!usageState.summary) {
    html += '<p class="empty">No summary data yet.</p>';
  } else {
    html += usageSummaryHtml(usageState.summary);
  }
  html += "</div>";

  // Reports
  html += '<div class="card"><div class="card-head"><h3>Reports</h3>' +
    '<span class="row-status">' + (usageState.reportsLoading ? "Loading…" : "Facts vs inferred · inferred metrics are tagged") + "</span></div>" +
    '<div class="row usage-filters">' +
    usageFilterSelect("usage-dimension", "Dimension", USAGE_DIMENSIONS, usageState.dimension) +
    usageFilterSelect("usage-period", "Period", USAGE_PERIODS, usageState.period) +
    '<div class="field"><label for="usage-from">From</label>' +
      '<input id="usage-from" class="settings-input" type="date" aria-label="From date" value="' + esc(usageState.from) + '"></div>' +
    '<div class="field"><label for="usage-to">To</label>' +
      '<input id="usage-to" class="settings-input" type="date" aria-label="To date" value="' + esc(usageState.to) + '"></div>' +
    "</div>" +
    '<div class="usage-reports-body">' + usageReportsHtml() + "</div></div>";

  // Allowances & fixed charges
  html += '<div class="card"><div class="card-head"><h3>Allowances &amp; fixed charges</h3>' +
    '<span class="row-status">Subscription allowance windows and recurring plan charges</span></div>' +
    usageAllowancesHtml() + "</div>";

  // Go vs OpenRouter comparison (comparison read from summary or reports).
  const cmp = usageComparison(usageState.summary) || usageComparison(usageState.reports);
  html += '<div class="card"><div class="card-head"><h3>OpenCode Go vs OpenRouter</h3>' +
    '<span class="row-status">Subscription allowance vs pay-as-you-go economics</span></div>' +
    usageComparisonHtml(cmp) + "</div>";

  // OpenRouter integration panel (optional; defensive against missing routes)
  html += '<div id="openrouter-panel" class="or-panel">' + orPanelHtml() + "</div>";

  setHtml(html);

  const refreshBtn = document.getElementById("usage-refresh-btn");
  if (refreshBtn) {
    refreshBtn.addEventListener("click", function () {
      if (usageState.loading) return;
      showUsage();
    });
  }
  view.querySelectorAll('[data-usage-retry="all"]').forEach(function (btn) {
    btn.addEventListener("click", function () {
      showUsage();
    });
  });
  const dimSelect = document.getElementById("usage-dimension");
  if (dimSelect) {
    dimSelect.addEventListener("change", function () {
      usageState.dimension = dimSelect.value || "overall";
      refreshUsageReports();
    });
  }
  const periodSelect = document.getElementById("usage-period");
  if (periodSelect) {
    periodSelect.addEventListener("change", function () {
      usageState.period = periodSelect.value || "daily";
      refreshUsageReports();
    });
  }
  const fromInput = document.getElementById("usage-from");
  if (fromInput) {
    fromInput.addEventListener("change", function () {
      usageState.from = fromInput.value || "";
      refreshUsageReports();
    });
  }
  const toInput = document.getElementById("usage-to");
  if (toInput) {
    toInput.addEventListener("change", function () {
      usageState.to = toInput.value || "";
      refreshUsageReports();
    });
  }
  wireOpenRouterPanel();
}

export { usageStatCard, usageSummaryHtml, usageReportsHtml, usageAllowancesHtml, usageComparisonHtml, usageIntegrationsHtml, usageFilterSelect, renderUsage };
