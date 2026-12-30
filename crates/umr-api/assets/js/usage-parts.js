import { badge, esc, fmtNum, list } from "./core.js";
import { USAGE_WINDOW_LABELS, usageAsObj, usageFactsSource, usageFmtAmount, usageFmtPercent, usageHumanize, usageMoneyHtml, usagePickNumber, usagePickRaw, usageState, usageTitleCase } from "./usage-core.js";

function usageAllowanceWindows(data) {
  if (!data) return [];
  if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
  if (typeof data !== "object") return [];
  const listKeys = ["allowances", "windows", "snapshots", "items", "data", "results"];
  for (let i = 0; i < listKeys.length; i++) {
    if (Array.isArray(data[listKeys[i]])) return data[listKeys[i]];
  }
  const src = (data.allowances && typeof data.allowances === "object" && !Array.isArray(data.allowances)) ? data.allowances : data;
  if (Array.isArray(src.windows)) return src.windows;
  if (src.allowances && Array.isArray(src.allowances)) return src.allowances;
  const out = [];
  ["rolling", "rolling_5h", "weekly", "monthly"].forEach(function (k) {
    if (src[k] && typeof src[k] === "object" && !Array.isArray(src[k])) {
      const item = Object.assign({}, src[k]);
      if (!item.window) item.window = k;
      out.push(item);
    }
  });
  return out;
}

function usageAllowancePercent(w) {
  if (!w || typeof w !== "object") return null;
  return usagePickNumber(w, ["percent_consumed", "percent", "used_percent", "consumption_percent", "allowance_percent"]);
}

function usageAllowanceSummaryHtml() {
  const windows = usageAllowanceWindows(usageState.allowances);
  if (!windows.length) return "—";
  const parts = [];
  windows.slice(0, 4).forEach(function (w) {
    const label = usageWindowLabel(w);
    const pct = usageAllowancePercent(w);
    if (pct === null) return;
    parts.push('<span class="currency-badge">' + esc(label) + " " + esc(usageFmtPercent(pct)) + "</span>");
  });
  if (!parts.length) return "—";
  return '<span class="usage-allowance-summary">' + parts.join(" ") + "</span>";
}

function usageWindowLabel(w) {
  const raw = w && (w.window || w.window_kind || w.kind || w.name);
  const key = String(raw === undefined || raw === null ? "" : raw).trim().toLowerCase();
  if (!key) return "Allowance";
  if (USAGE_WINDOW_LABELS[key]) return USAGE_WINDOW_LABELS[key];
  return usageTitleCase(key.replace(/[_\-]+/g, " "));
}

function usageAllowanceStatusKind(status) {
  const s = String(status === undefined || status === null ? "" : status).trim().toLowerCase();
  if (!s) return "muted";
  if (s === "ok" || s === "normal" || s === "healthy" || s === "active" || s === "available") return "ok";
  if (s === "rate_limited" || s === "rate-limited" || s === "limited" || s === "exceeded" || s === "exhausted" || s === "blocked") return "err";
  if (s === "warning" || s === "warn" || s === "near_limit" || s === "degraded") return "warn";
  return "muted";
}

function usageStatusBadge(status) {
  const s = String(status === undefined || status === null ? "" : status).trim();
  if (!s) return "";
  return badge(usageTitleCase(s.replace(/[_\-]+/g, " ")), usageAllowanceStatusKind(s));
}

function usageFixedChargeList(data) {
  if (!data) return [];
  if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
  if (typeof data !== "object") return [];
  const keys = ["fixed_charges", "charges", "items", "records"];
  for (let i = 0; i < keys.length; i++) {
    const v = data[keys[i]];
    if (Array.isArray(v)) return v;
    if (v && typeof v === "object") {
      return Object.keys(v).map(function (k) {
        const item = v[k];
        if (item && typeof item === "object" && !Array.isArray(item)) return Object.assign({ currency: k }, item);
        return { currency: k, amount: item };
      });
    }
  }
  return [];
}

function usageFixedCharges() {
  if (usageState.allowances && usageState.allowances.fixed_charges !== undefined) {
    return usageFixedChargeList(usageState.allowances);
  }
  return usageFixedChargeList(usageState.fixedCharges);
}

function usageReportRows(data) {
  if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
  if (!data || typeof data !== "object") return [];
  const keys = ["rows", "groups", "buckets", "items", "results", "data"];
  for (let i = 0; i < keys.length; i++) {
    if (Array.isArray(data[keys[i]])) return data[keys[i]];
  }
  return [];
}

function usageRowKey(row) {
  const v = usagePickRaw(row, ["group", "key", "label", "bucket", "period", "name", "dimension_value", "id"]);
  if (v === undefined) return "—";
  if (typeof v === "object") return usageHumanize(usagePickRaw(v, ["key", "label", "name", "value"]) || "");
  return String(v);
}

function usageAllowanceCell(row) {
  const src = usageFactsSource(row);
  const inf = usageAsObj(row && row.inferred);
  const candidates = [src, inf];
  for (let s = 0; s < candidates.length; s++) {
    const obj = candidates[s];
    if (!obj) continue;
    const raw = usagePickRaw(obj, ["allowance_percent", "allowance_consumption", "allowance", "percent_consumed", "allowance_equivalence"]);
    if (raw === undefined) continue;
    if (typeof raw === "number") return esc(usageFmtPercent(raw));
    if (typeof raw === "string") return esc(raw);
    if (typeof raw === "object" && !Array.isArray(raw)) {
      const pct = usagePickNumber(raw, ["percent_consumed", "percent", "used_percent"]);
      const listVal = usagePickRaw(raw, ["equivalent_list_value", "estimated_list_value", "list_value", "estimated_cost", "cost"]);
      const bits = [];
      if (pct !== null) bits.push(esc(usageFmtPercent(pct)));
      if (listVal !== undefined) bits.push(usageMoneyHtml(listVal));
      if (raw.window) bits.unshift(esc(String(raw.window)));
      if (bits.length) return bits.join(" · ");
    }
  }
  return "—";
}

function usageOutcomesCell(m) {
  if (!m.hasOutcomes) return "—";
  const parts = [];
  if (m.completed !== null) parts.push(esc(fmtNum(m.completed)) + " completed");
  if (m.failed !== null) parts.push(esc(fmtNum(m.failed)) + " failed");
  if (!parts.length) return "—";
  return parts.join(" · ");
}

function usageInferredCell(raw, kind) {
  if (raw === null || raw === undefined) return "—";
  let val;
  if (kind === "money") {
    if (typeof raw === "number" || typeof raw === "string") {
      const n = Number(raw);
      val = isFinite(n) ? usageFmtAmount(n) : esc(String(raw));
    } else {
      val = usageMoneyHtml(raw);
    }
  } else {
    if (typeof raw === "number" || typeof raw === "string") {
      const n = Number(raw);
      val = isFinite(n) ? usageFmtAmount(n) : esc(String(raw));
    } else {
      val = esc(String(raw));
    }
  }
  if (val === "—") return "—";
  return '<span class="usage-inferred-val">&#126; ' + val + '</span><span class="tag-inferred" title="Inferred metric (derived, not a measured fact)">inferred</span>';
}

function usageComparison(data) {
  if (!data || typeof data !== "object") return null;
  const cands = [
    data.comparison,
    data.compare,
    data.go_vs_openrouter,
    data.go_vs_openrouter_comparison,
    data.facts && data.facts.comparison,
    data.totals && data.totals.comparison
  ];
  for (let i = 0; i < cands.length; i++) {
    if (cands[i] && typeof cands[i] === "object" && !Array.isArray(cands[i])) return cands[i];
  }
  return null;
}

function usageIntegrationRows(data) {
  if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
  if (!data || typeof data !== "object") return [];
  const keys = ["integrations", "records", "compatibilities", "adapters", "items", "data"];
  for (let i = 0; i < keys.length; i++) {
    if (Array.isArray(data[keys[i]])) return data[keys[i]];
  }
  return [];
}

function usageCompatCell(v) {
  if (v === null || v === undefined || v === "") return "—";
  if (Array.isArray(v)) {
    const items = v.map(function (x) {
      if (x && typeof x === "object") return usageHumanize(usagePickRaw(x, ["label", "name", "method", "value", "id"]) || "");
      return usageHumanize(x);
    }).filter(Boolean);
    return items.length ? esc(items.join(", ")) : "—";
  }
  if (typeof v === "object") {
    const parts = [];
    Object.keys(v).forEach(function (k) {
      const st = v[k];
      if (st === null || st === undefined || st === "") return;
      if (typeof st === "boolean") {
        if (st) parts.push(usageHumanize(k));
        return;
      }
      parts.push(usageHumanize(k) + " (" + usageHumanize(st) + ")");
    });
    return parts.length ? esc(parts.join(", ")) : "—";
  }
  if (typeof v === "boolean") return v ? badge("Yes", "ok") : badge("No", "muted");
  return esc(usageHumanize(v) || String(v));
}

function usageCompatBoolCell(v) {
  if (v === null || v === undefined || v === "") return "—";
  if (typeof v === "boolean") return v ? badge("Yes", "ok") : badge("No", "muted");
  const s = String(v).trim().toLowerCase();
  if (s === "true" || s === "yes" || s === "supported" || s === "full") return badge("Yes", "ok");
  if (s === "false" || s === "no" || s === "none" || s === "unsupported") return badge("No", "muted");
  if (s === "partial" || s === "partially supported" || s === "partial support" || s === "limited") return badge("Partial", "warn");
  return usageCompatCell(v);
}

function usageCompatStatusKind(status) {
  const s = String(status === undefined || status === null ? "" : status).trim().toLowerCase();
  if (s === "supported") return "ok";
  if (s === "experimental") return "info";
  if (s === "researching") return "warn";
  if (s === "deprecated") return "err";
  return "muted";
}

function usageDocsCell(v) {
  const list = [];
  function add(it) {
    if (it === null || it === undefined || it === "") return;
    if (typeof it === "string") {
      list.push({ label: it, url: it });
      return;
    }
    if (typeof it === "object") {
      const url = it.url || it.href || it.link || "";
      const label = it.label || it.title || it.name || url;
      if (label || url) list.push({ label: label || url, url: url || "" });
    }
  }
  if (Array.isArray(v)) v.forEach(add);
  else if (typeof v === "object") add(v);
  else add(v);
  if (!list.length) return "—";
  return list.map(function (l) {
    const url = String(l.url || "");
    const label = esc(l.label || url || "docs");
    if (!/^(https?:\/\/|\/)/i.test(url)) return label;
    return '<a class="usage-docs-link" href="' + esc(url) + '" target="_blank" rel="noopener">' + label + "</a>";
  }).join(", ");
}

// ---- Usage tab: renderers ------------------------------------------------

export { usageAllowanceWindows, usageAllowancePercent, usageAllowanceSummaryHtml, usageWindowLabel, usageAllowanceStatusKind, usageStatusBadge, usageFixedChargeList, usageFixedCharges, usageReportRows, usageRowKey, usageAllowanceCell, usageOutcomesCell, usageInferredCell, usageComparison, usageIntegrationRows, usageCompatCell, usageCompatBoolCell, usageCompatStatusKind, usageDocsCell };
