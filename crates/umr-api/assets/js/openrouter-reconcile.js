import { badge, esc, field, list, table } from "./core.js";
import { OR_METRIC_DEFS, openRouterState, orFirstKeyRaw, orMapAdd, orMapHtml, orMoneyToMap, orNotice, orUnavailable, orValueText } from "./openrouter-core.js";
import { usageAsObj, usageCurrencyLabel, usageFmtAmount, usagePickRaw } from "./usage-core.js";

function orDerivedReconcileMaps(report) {
  const act = usageAsObj(report.activity);
  const gens = usageAsObj(report.generations);
  const cred = usageAsObj(report.credits);
  const pur = usageAsObj(report.purchases);
  const totals = usageAsObj(usagePickRaw(report, ["currency_totals", "totals"]) || {});
  const analytics = usageAsObj(report.analytics);
  function defCurFor(section) {
    return (section && section.currency) || report.currency || "unspecified";
  }
  function fromSection(section, keys, defCur) {
    if (!section || typeof section !== "object") return {};
    const hit = orFirstKeyRaw(section, keys);
    if (!hit) return {};
    return orMoneyToMap(hit.raw, hit.key, section.currency || defCur || "unspecified");
  }
  function firstMap(list) {
    for (let i = 0; i < list.length; i++) {
      if (list[i] && Object.keys(list[i]).length) return list[i];
    }
    return {};
  }
  const actDef = defCurFor(act);
  const genDef = defCurFor(gens);
  const credDef = defCurFor(cred);
  const purDef = defCurFor(pur);

  const activity = firstMap([
    fromSection(act, ["usage", "usage_nanos", "usage_usd", "spend", "usage_spend", "total_usage", "cost"], actDef),
    fromSection(totals, ["activity_spend", "activity", "activity_usage"], actDef)
  ]);
  const generation = firstMap([
    fromSection(gens, ["recorded_cost", "total_cost", "actual_cost", "actual_spend", "total_cost_nanos", "generation_cost", "cost"], genDef),
    fromSection(totals, ["generation_cost", "generations", "generation_recorded_cost", "generation_total"], genDef)
  ]);
  const credits = firstMap([
    fromSection(cred, ["consumed", "credits_consumed", "total_usage", "usage", "delta_usage", "delta", "total_usage_nanos"], credDef),
    fromSection(totals, ["credits_consumed", "credits", "credits_usage", "credits_total"], credDef)
  ]);
  const byokEstimated = firstMap([
    fromSection(gens, ["byok_estimated", "estimated_upstream_cost", "estimated_upstream", "estimated_byok", "byok_estimate"], genDef),
    fromSection(act, ["byok_estimated", "estimated_byok", "estimated_upstream_cost"], actDef),
    fromSection(analytics, ["byok_usage", "byok_usage_estimate", "estimated_byok", "byok_estimated"], defCurFor(analytics))
  ]);
  const byokActual = firstMap([
    fromSection(gens, ["byok_actual", "actual_upstream_cost", "upstream_inference_cost", "actual_upstream"], genDef),
    fromSection(act, ["byok_usage_inference", "byok_usage_inference_nanos", "byok_actual"], actDef),
    fromSection(totals, ["byok_actual", "byok_actual_cost", "actual_upstream"], "unspecified")
  ]);
  const purchaseFees = firstMap([
    fromSection(pur, ["platform_fee", "platform_fees", "fee_total", "platform_fee_total", "platform_fee_nanos", "purchase_fees"], purDef),
    fromSection(totals, ["purchase_fees", "platform_fees", "purchase_fee"], "unspecified")
  ]);
  const purchasesCharged = firstMap([
    fromSection(pur, ["total_charged", "total_charged_total", "purchases_total_charged", "charged_total"], purDef),
    fromSection(totals, ["purchases_total_charged", "purchases_charged"], "unspecified")
  ]);
  const remaining = firstMap([
    fromSection(cred, ["remaining_credit", "remaining_balance", "remaining", "remaining_credit_nanos", "remaining_nanos"], credDef),
    fromSection(totals, ["remaining_balance", "remaining_credit"], credDef)
  ]);
  let totalSpend = firstMap([
    fromSection(totals, ["total_spend", "total"], "unspecified"),
    fromSection(report, ["total_spend"], defCurFor(report))
  ]);
  if (!Object.keys(totalSpend).length) totalSpend = orMapAdd(credits, byokActual);

  return {
    activity: activity,
    generation: generation,
    credits: credits,
    byok_estimated: byokEstimated,
    byok_actual: byokActual,
    purchase_fees: purchaseFees,
    purchases_charged: purchasesCharged,
    remaining: remaining,
    total_spend: totalSpend
  };
}

function orExplicitCurrencyItems(raw) {
  if (Array.isArray(raw)) {
    return raw.filter(function (x) { return x && typeof x === "object"; });
  }
  if (raw && typeof raw === "object") {
    const keys = Object.keys(raw);
    if (!keys.length) return [];
    const looksCur = keys.every(function (k) {
      return /^(unspecified|[A-Z]{3,8})$/.test(k) && raw[k] && typeof raw[k] === "object" && !Array.isArray(raw[k]);
    });
    if (looksCur) {
      return keys.map(function (k) {
        return Object.assign({ currency: k }, raw[k]);
      });
    }
  }
  return [];
}

function orComparisonTableHtml(report) {
  const explicitRaw = usagePickRaw(report, ["currency_comparison", "comparison", "currency_rows", "currencies", "by_currency"]);
  const items = orExplicitCurrencyItems(explicitRaw);
  let rows = [];
  if (items.length) {
    rows = items.map(function (item) {
      const cur = usageCurrencyLabel(usagePickRaw(item, ["currency", "code", "currency_code"]) || "unspecified");
      const cells = OR_METRIC_DEFS.map(function (def) {
        const hit = orFirstKeyRaw(item, def.keys);
        if (!hit) return "—";
        const defCur = item.currency || cur;
        return orMapHtml(orMoneyToMap(hit.raw, /nanos/i.test(hit.key) ? hit.key : "amount", defCur));
      });
      return [esc(cur)].concat(cells);
    });
  } else {
    const maps = orDerivedReconcileMaps(report);
    const currencies = {};
    OR_METRIC_DEFS.forEach(function (def) {
      Object.keys(maps[def.id] || {}).forEach(function (c) { currencies[c] = true; });
    });
    Object.keys(currencies).sort().forEach(function (cur) {
      const cells = OR_METRIC_DEFS.map(function (def) {
        const val = maps[def.id] && maps[def.id][cur];
        if (val === undefined || val === null || !isFinite(Number(val))) return "—";
        return '<span class="currency-badge">' + esc(cur) + " " + esc(usageFmtAmount(Number(val))) + "</span>";
      });
      rows.push([esc(cur)].concat(cells));
    });
  }
  if (!rows.length) return '<p class="empty">No reconciliation totals available.</p>';
  return table(
    ["Currency", "Activity spend", "Generation recorded cost", "Credits consumed", "BYOK estimated (info)", "BYOK actual", "Purchase fees", "Purchases charged", "Remaining balance", "Total spend"],
    rows
  );
}

function orDiscrepancyKey(kind) {
  return String(kind === undefined || kind === null ? "" : kind).toLowerCase().replace(/[^a-z]/g, "");
}

function orDiscrepancyLabel(kind) {
  const key = orDiscrepancyKey(kind);
  const labels = {
    rounding: "Rounding",
    incompleteimport: "Incomplete import",
    delayedrecord: "Delayed record",
    periodmismatch: "Period mismatch",
    scopemismatch: "Scope mismatch",
    missingactivitywindow: "Missing activity window",
    missinggenerationlink: "Missing generation link",
    currencymismatch: "Currency mismatch",
    unknown: "Unknown"
  };
  if (labels[key]) return labels[key];
  const raw = String(kind === undefined || kind === null || kind === "" ? "unknown" : kind);
  return raw.replace(/[_-]+/g, " ").replace(/\b\w/g, function (c) { return c.toUpperCase(); });
}

function orDiscrepancyBadgeKind(kind) {
  const key = orDiscrepancyKey(kind);
  if (["rounding", "delayedrecord", "periodmismatch"].indexOf(key) !== -1) return "info";
  if (["missingactivitywindow", "missinggenerationlink"].indexOf(key) !== -1) return "warn";
  if (["incompleteimport", "scopemismatch", "currencymismatch", "unknown"].indexOf(key) !== -1) return "err";
  return "warn";
}

function orEvidenceHtml(ev) {
  if (ev === undefined || ev === null || ev === "") return "—";
  let s;
  if (typeof ev === "string") s = ev;
  else if (typeof ev === "number" || typeof ev === "boolean") s = String(ev);
  else {
    try { s = JSON.stringify(ev); } catch (_) { s = String(ev); }
  }
  if (s.length > 320) s = s.slice(0, 317) + "…";
  return esc(s);
}

function orReconciliationHtml(rawReport) {
  let report = rawReport;
  if (Array.isArray(report)) report = { discrepancies: report };
  report = usageAsObj(report);
  let html = "";
  const range = usagePickRaw(report, ["range", "date_range"]);
  if (range) html += '<p class="usage-note">Reconciliation range: <code>' + orValueText(range) + "</code></p>";
  const act = usageAsObj(report.activity);
  const coverage = usagePickRaw(act, ["coverage_window", "coverage", "date_range", "dates", "range"]);
  if (coverage) html += '<p class="usage-note">Activity coverage: <code>' + orValueText(coverage) + "</code></p>";
  html += '<h4 class="or-subhead">Per-currency comparison</h4>';
  html += orComparisonTableHtml(report);
  html += '<h4 class="or-subhead">Discrepancies</h4>';
  let discrepancies = [];
  if (Array.isArray(report.discrepancies)) discrepancies = report.discrepancies;
  else if (Array.isArray(report.issues)) discrepancies = report.issues;
  if (!discrepancies.length) {
    html += '<p class="usage-note">No discrepancies returned by the reconciliation report for this scope.</p>';
  } else {
    const rows = discrepancies.map(function (d) {
      d = usageAsObj(d);
      const kindRaw = usagePickRaw(d, ["kind", "classification", "type", "class"]) || "unknown";
      const amountRaw = usagePickRaw(d, ["amount", "currency_amount", "difference"]);
      const cur = usagePickRaw(d, ["currency"]) || "unspecified";
      const amountHtml = amountRaw === undefined ? "—" : orMapHtml(orMoneyToMap(amountRaw, "amount", cur));
      const evidence = usagePickRaw(d, ["evidence", "detail", "details", "message", "note"]);
      return [badge(orDiscrepancyLabel(kindRaw), orDiscrepancyBadgeKind(kindRaw)), amountHtml, orEvidenceHtml(evidence)];
    });
    html += table(["Classification", "Amount", "Evidence"], rows);
  }
  return html;
}

function orReconciliationCardHtml() {
  const unavailable = orUnavailable(openRouterState.reconcileError);
  let html = '<div class="card"><div class="card-head"><h3>OpenRouter reconciliation</h3>' +
    '<span class="row-status">Activity vs generation costs vs credits vs BYOK vs purchases/fees · per currency</span></div>';
  html += '<div class="or-toolbar">' +
    '<div class="field"><label for="or-reconcile-from">From (optional)</label>' +
    '<input id="or-reconcile-from" class="settings-input" type="date" value="' + esc(openRouterState.reconcileFrom) + '" aria-label="Reconcile from date"></div>' +
    '<div class="field"><label for="or-reconcile-to">To (optional)</label>' +
    '<input id="or-reconcile-to" class="settings-input" type="date" value="' + esc(openRouterState.reconcileTo) + '" aria-label="Reconcile to date"></div>' +
    '<button type="button" class="btn btn-sm" data-or-action="reconcile"' + (openRouterState.reconcileLoading || unavailable ? " disabled" : "") + ">" +
    (openRouterState.reconcileLoading ? "Running…" : "Run reconciliation") + "</button></div>";
  if (openRouterState.reconcileError) {
    html += orNotice(openRouterState.reconcileError, "OpenRouter reconciliation");
  } else if (!openRouterState.reconcile) {
    html += '<p class="state">' + ((openRouterState.loading || openRouterState.reconcileLoading) ? "Loading reconciliation…" : "No reconciliation report yet.") + "</p>";
  } else {
    html += orReconciliationHtml(openRouterState.reconcile);
  }
  html += '<p class="usage-note"><strong>Anti-double-count:</strong> credits consumed (inference) and BYOK actual upstream cost are the expense columns; credit purchase fees and purchases charged are separate cash-flow/prepayment records — purchases are not double-counted as inference spend; estimates are informational only and shown separately. All totals are per currency — never mixed or FX-converted.</p>';
  html += '</div>';
  return html;
}

function orParseMoneyInput(raw, label, positive) {
  const s = String(raw === undefined || raw === null ? "" : raw).trim();
  if (!s) throw new Error(label + " is required.");
  const n = Number(s);
  if (!isFinite(n) || n < 0) throw new Error(label + " must be a non-negative number.");
  if (positive && n <= 0) throw new Error(label + " must be greater than zero.");
  return n;
}

export { orDerivedReconcileMaps, orExplicitCurrencyItems, orComparisonTableHtml, orDiscrepancyKey, orDiscrepancyLabel, orDiscrepancyBadgeKind, orEvidenceHtml, orReconciliationHtml, orReconciliationCardHtml, orParseMoneyInput };
