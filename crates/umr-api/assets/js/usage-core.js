import { api, appState, badge, errHtml, esc, fmtNum, list, loading } from "./core.js";
import { loadOpenRouter } from "./openrouter-panels.js";
import { renderUsage } from "./usage-view.js";

const USAGE_DIMENSIONS = [
  { value: "overall", label: "Overall" },
  { value: "provider", label: "Provider" },
  { value: "model", label: "Model" },
  { value: "agent", label: "Coding agent" },
  { value: "project", label: "Project" },
  { value: "subagent", label: "Subagent" },
  { value: "session", label: "Session" },
  { value: "task", label: "Task" }
];
const USAGE_PERIODS = [
  { value: "daily", label: "Daily" },
  { value: "weekly", label: "Weekly" },
  { value: "monthly", label: "Monthly" }
];
const USAGE_WINDOW_LABELS = {
  rolling: "Rolling 5h",
  rolling_5h: "Rolling 5h",
  "5h": "Rolling 5h",
  weekly: "Weekly",
  monthly: "Monthly"
};

const usageState = {
  dimension: "overall",
  period: "daily",
  from: "",
  to: "",
  loaded: false,
  loading: false,
  reportsLoading: false,
  requestId: 0,
  reportsRequestId: 0,
  summary: null,
  summaryError: null,
  reports: null,
  reportsError: null,
  allowances: null,
  allowancesError: null,
  fixedCharges: null,
  integrations: null,
  integrationsError: null
};

function usageIsMissing(err) {
  return !!(err && (err.status === 404 || err.status === 405 || err.status === 501));
}

function usageRetryNotice(err, label) {
  const what = label || "Usage telemetry";
  const missing = usageIsMissing(err);
  const msg = missing
    ? esc(what) + " is unavailable (API not enabled yet). Retry once the usage routes are enabled."
    : "Could not load " + esc(what) + ": " + errHtml(err);
  return (
    '<div class="notice notice-' + (missing ? "info" : "err") + ' usage-notice">' + msg +
    ' <button type="button" class="btn btn-sm usage-retry-btn" data-usage-retry="all">Retry</button></div>'
  );
}

function usageAsObj(v) {
  return v && typeof v === "object" && !Array.isArray(v) ? v : {};
}

function usagePickRaw(obj, keys) {
  if (!obj || typeof obj !== "object") return undefined;
  for (let i = 0; i < keys.length; i++) {
    const v = obj[keys[i]];
    if (v !== undefined && v !== null && v !== "") return v;
  }
  return undefined;
}

function usagePickNumber(obj, keys) {
  if (!obj || typeof obj !== "object") return null;
  for (let i = 0; i < keys.length; i++) {
    const v = obj[keys[i]];
    if (v === undefined || v === null || v === "") continue;
    if (typeof v === "number" && isFinite(v)) return v;
    if (typeof v === "string" && v.trim() !== "" && isFinite(Number(v))) return Number(v);
    if (typeof v === "object" && v.nanos !== undefined) {
      const n = Number(v.nanos);
      if (isFinite(n)) return n;
    }
  }
  return null;
}

function usageNanosScale(n) {
  // Mirrors the money-map heuristic: integer magnitudes >= 100000 are
  // assumed to be nano-units (~$0.0001), smaller values are major units.
  if (Number.isInteger(n) && Math.abs(n) >= 100000) return n / 1e9;
  return n;
}

function usageToNanosAmount(v) {
  const n = typeof v === "number" ? v : Number(v);
  if (!isFinite(n)) return null;
  return n / 1e9;
}

function usageToAmount(v) {
  if (v === null || v === undefined || v === "") return null;
  if (typeof v === "object") {
    if (v.nanos !== undefined) return usageToNanosAmount(v.nanos);
    if (v.amount_nanos !== undefined) return usageToNanosAmount(v.amount_nanos);
    if (v.amount !== undefined) return usageToAmount(v.amount);
    if (v.value !== undefined) return usageToAmount(v.value);
    return null;
  }
  const n = typeof v === "number" ? v : Number(v);
  if (!isFinite(n)) return null;
  return usageNanosScale(n);
}

function usageMoneyList(raw) {
  if (raw === null || raw === undefined || raw === "") return [];
  if (typeof raw === "number" || typeof raw === "string") {
    const n = Number(raw);
    if (!isFinite(n)) return [];
    return [{ currency: "unspecified", amount: usageNanosScale(n) }];
  }
  if (Array.isArray(raw)) {
    // Already-normalised [{currency, amount}] list (from usageMetrics / callers).
    if (raw.length && raw.every(function (it) {
      return it && typeof it === "object" && typeof it.currency === "string" &&
        typeof it.amount === "number" && it.nanos === undefined && it.amount_nanos === undefined;
    })) {
      return raw;
    }
    const out = [];
    raw.forEach(function (it) {
      if (!it || typeof it !== "object") return;
      let amt = null;
      if (it.nanos !== undefined) amt = usageToNanosAmount(it.nanos);
      else if (it.amount_nanos !== undefined) amt = usageToNanosAmount(it.amount_nanos);
      else if (it.amount !== undefined) amt = usageToAmount(it.amount);
      else if (it.value !== undefined) amt = usageToAmount(it.value);
      if (amt !== null && isFinite(amt)) {
        out.push({ currency: usageCurrencyLabel(it.currency), amount: amt });
      }
    });
    return out;
  }
  if (typeof raw === "object") {
    if (raw.by_currency && typeof raw.by_currency === "object") return usageMoneyList(raw.by_currency);
    if (raw.currency !== undefined && (raw.nanos !== undefined || raw.amount !== undefined || raw.value !== undefined || raw.amount_nanos !== undefined)) {
      const amt = raw.nanos !== undefined ? usageToNanosAmount(raw.nanos)
        : raw.amount_nanos !== undefined ? usageToNanosAmount(raw.amount_nanos)
          : usageToAmount(raw.amount !== undefined ? raw.amount : raw.value);
      return amt !== null && isFinite(amt) ? [{ currency: usageCurrencyLabel(raw.currency), amount: amt }] : [];
    }
    // Currency map { USD: 0.0123, EUR: {nanos: ...} }.
    const out = [];
    Object.keys(raw).forEach(function (k) {
      if (["nanos", "amount", "value", "amount_nanos", "by_currency", "currency"].indexOf(k) !== -1) return;
      const v = raw[k];
      let amt = null;
      if (v && typeof v === "object") {
        if (v.nanos !== undefined) amt = usageToNanosAmount(v.nanos);
        else if (v.amount_nanos !== undefined) amt = usageToNanosAmount(v.amount_nanos);
        else amt = usageToAmount(v.amount !== undefined ? v.amount : v.value);
      } else {
        amt = usageToAmount(v);
      }
      if (amt !== null && isFinite(amt)) {
        out.push({ currency: usageCurrencyLabel(k), amount: amt });
      }
    });
    out.sort(function (a, b) { return a.currency.localeCompare(b.currency); });
    return out;
  }
  return [];
}

function usageCurrencyLabel(c) {
  const s = c === null || c === undefined ? "" : String(c).trim();
  if (!s || s.toLowerCase() === "null" || s.toLowerCase() === "none" || s.toLowerCase() === "unknown") return "unspecified";
  return s;
}

function usagePickMoney(obj, keys) {
  if (!obj || typeof obj !== "object") return null;
  const sources = [];
  if (obj.currency_totals && typeof obj.currency_totals === "object") sources.push(obj.currency_totals);
  if (obj.totals && typeof obj.totals === "object") sources.push(obj.totals);
  if (obj.facts && typeof obj.facts === "object") sources.push(obj.facts);
  sources.push(obj);
  for (let s = 0; s < sources.length; s++) {
    const src = sources[s];
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      if (!src || src[k] === undefined || src[k] === null) continue;
      let raw = src[k];
      if (k.indexOf("_nanos") !== -1) {
        if (typeof raw === "number" || typeof raw === "string") {
          raw = [{ currency: "unspecified", nanos: raw }];
        } else if (raw && typeof raw === "object" && !Array.isArray(raw) && raw.currency === undefined) {
          raw = Object.keys(raw).map(function (c) { return { currency: c, nanos: raw[c] }; });
        }
      }
      const list = usageMoneyList(raw);
      if (list.length) return list;
    }
  }
  return null;
}

function usageFmtAmount(n) {
  if (n === null || n === undefined) return "—";
  const v = Number(n);
  if (!isFinite(v)) return "—";
  const abs = Math.abs(v);
  if (abs === 0) return "0.00";
  if (abs < 0.0001) return v.toFixed(6);
  if (abs < 1) return v.toFixed(4);
  return v.toFixed(2);
}

function usageMoneyHtml(raw) {
  const list = usageMoneyList(raw);
  if (!list.length) return "—";
  return '<span class="currency-list">' + list.map(function (m) {
    return '<span class="currency-badge">' + esc(m.currency) + " " + esc(usageFmtAmount(m.amount)) + "</span>";
  }).join(" ") + "</span>";
}

function usageFmtRatio(v) {
  if (v === null || v === undefined) return "—";
  const n = Number(v);
  if (!isFinite(n)) return "—";
  return n.toFixed(2);
}

function usageFmtCacheRate(v) {
  if (v === null || v === undefined) return "—";
  const n = Number(v);
  if (!isFinite(n)) return "—";
  // Normalised to a 0..1 fraction; tolerate percentage values > 1.
  const frac = n > 1 ? n / 100 : n;
  return (frac * 100).toFixed(1).replace(/\.0$/, "") + "%";
}

function usageFmtPercent(v) {
  if (v === null || v === undefined) return "—";
  const n = Number(v);
  if (!isFinite(n)) return "—";
  return (n % 1 === 0 ? String(n) : n.toFixed(1)) + "%";
}

function usageFmtTimestamp(value) {
  if (value === null || value === undefined || value === "") return "—";
  let ms = null;
  if (typeof value === "number" && isFinite(value)) {
    ms = value < 1e12 ? value * 1000 : value;
  } else {
    const s = String(value).trim();
    if (/^\d+(\.\d+)?$/.test(s)) {
      const n = Number(s);
      ms = n < 1e12 ? n * 1000 : n;
    } else {
      const d = new Date(s);
      if (!isNaN(d.getTime())) ms = d.getTime();
    }
  }
  if (ms !== null) {
    const d = new Date(ms);
    if (!isNaN(d.getTime())) {
      try {
        return d.toLocaleString(undefined, { year: "numeric", month: "short", day: "2-digit", hour: "2-digit", minute: "2-digit" });
      } catch (_) { return d.toISOString(); }
    }
  }
  return String(value);
}

function usageHumanize(v) {
  const s = String(v === undefined || v === null ? "" : v).trim();
  if (!s) return "";
  return s.replace(/[_\-]+/g, " ").replace(/([a-z0-9])([A-Z])/g, "$1 $2").replace(/\s+/g, " ").toLowerCase();
}

function usageTitleCase(v) {
  const s = String(v === undefined || v === null ? "" : v).trim();
  if (!s) return "";
  return s.charAt(0).toUpperCase() + s.slice(1);
}

function usageFactsSource(obj) {
  if (!obj || typeof obj !== "object") return {};
  const base = Object.assign({}, obj);
  if (obj.facts && typeof obj.facts === "object" && !Array.isArray(obj.facts)) {
    return Object.assign(base, obj.facts);
  }
  if (obj.totals && typeof obj.totals === "object" && !Array.isArray(obj.totals)) {
    return Object.assign(base, obj.totals);
  }
  return base;
}

function usageMetrics(obj) {
  const src = usageFactsSource(obj);
  const inferredRaw = usageAsObj(obj && obj.inferred);
  const srcInferred = usageAsObj(src.inferred);
  const inf = Object.keys(inferredRaw).length ? inferredRaw : srcInferred;

  const requests = usagePickNumber(src, ["requests", "request_count", "count"]);
  const totalTokens = usagePickNumber(src, ["total_tokens", "tokens", "tokens_total"]);
  const inputTokens = usagePickNumber(src, ["input_tokens", "tokens_input", "prompt_tokens", "input"]);
  const outputTokens = usagePickNumber(src, ["output_tokens", "tokens_output", "completion_tokens", "output"]);
  const cacheRead = usagePickNumber(src, ["cache_read_tokens", "cache_read", "tokens_cache_read", "cache_read_input_tokens", "cached_tokens"]);

  let ioRatio = usagePickNumber(src, ["input_output_ratio", "io_ratio", "input_to_output_ratio", "input_output"]);
  if (ioRatio === null && inputTokens !== null && outputTokens !== null && outputTokens > 0) {
    ioRatio = inputTokens / outputTokens;
  }
  let cacheHitRate = usagePickNumber(src, ["cache_hit_rate", "cache_hit_ratio", "cache_hit", "cache_ratio"]);
  if (cacheHitRate === null && cacheRead !== null && inputTokens !== null && (inputTokens + cacheRead) > 0) {
    cacheHitRate = cacheRead / (inputTokens + cacheRead);
  }

  const actualSpend = usagePickMoney(obj, ["actual_spend", "actual_cost", "actual_cost_nanos", "actual"]);
  const estimatedSpend = usagePickMoney(obj, ["estimated_spend", "estimated_list", "estimated_list_value", "estimated_cost", "estimated_cost_nanos", "estimate"]);

  const outcomeSrc = usageAsObj(src.outcomes);
  const objOutcomes = usageAsObj(obj && obj.outcomes);
  let completed = usagePickNumber(outcomeSrc, ["completed", "completed_tasks", "tasks_completed", "success"]);
  let failed = usagePickNumber(outcomeSrc, ["failed", "failed_tasks", "tasks_failed", "failure"]);
  if (completed === null && Object.keys(objOutcomes).length) {
    completed = usagePickNumber(objOutcomes, ["completed", "completed_tasks", "tasks_completed", "success"]);
  }
  if (failed === null && Object.keys(objOutcomes).length) {
    failed = usagePickNumber(objOutcomes, ["failed", "failed_tasks", "tasks_failed", "failure"]);
  }
  if (completed === null) completed = usagePickNumber(src, ["completed_tasks", "tasks_completed", "outcomes_completed"]);
  if (failed === null) failed = usagePickNumber(src, ["failed_tasks", "tasks_failed", "outcomes_failed"]);

  const costPerTaskRaw = usagePickRaw(inf, ["cost_per_task", "cost_per_completed_task", "cost_per_task_value"]);
  const costPerTask = costPerTaskRaw !== undefined ? costPerTaskRaw
    : usagePickRaw(src, ["cost_per_task", "cost_per_completed_task"]);
  const requestsPerTaskRaw = usagePickRaw(inf, ["requests_per_task", "requests_per_completed_task"]);
  const requestsPerTask = requestsPerTaskRaw !== undefined ? requestsPerTaskRaw
    : usagePickRaw(src, ["requests_per_task", "requests_per_completed_task"]);

  return {
    requests: requests,
    totalTokens: totalTokens,
    inputTokens: inputTokens,
    outputTokens: outputTokens,
    cacheRead: cacheRead,
    ioRatio: ioRatio,
    cacheHitRate: cacheHitRate,
    actualSpend: actualSpend,
    estimatedSpend: estimatedSpend,
    completed: completed,
    failed: failed,
    hasOutcomes: completed !== null || failed !== null,
    costPerTask: costPerTask === undefined ? null : costPerTask,
    requestsPerTask: requestsPerTask === undefined ? null : requestsPerTask
  };
}

function usageCount(v) {
  if (v === null || v === undefined || v === "") return "—";
  const n = Number(v);
  return isFinite(n) ? fmtNum(n) : esc(String(v));
}

// ---- Usage tab: loaders --------------------------------------------------

function usageReportsUrl() {
  const params = [
    "dimension=" + encodeURIComponent(usageState.dimension),
    "period=" + encodeURIComponent(usageState.period)
  ];
  if (usageState.from) params.push("from=" + encodeURIComponent(usageState.from));
  if (usageState.to) params.push("to=" + encodeURIComponent(usageState.to));
  return "/api/v1/usage/reports?" + params.join("&");
}

async function showUsage() {
  const allId = ++usageState.requestId;
  usageState.reportsRequestId += 1;
  usageState.loading = true;
  usageState.reportsLoading = false;
  if (!usageState.loaded) loading("usage");
  else renderUsage();

  // The OpenRouter panel loads independently so the existing usage cards
  // render immediately even when the OpenRouter routes are not enabled.
  loadOpenRouter(false);

  const results = await Promise.allSettled([
    api("/api/v1/usage/summary"),
    api(usageReportsUrl()),
    api("/api/v1/usage/allowances"),
    api("/api/v1/usage/fixed-charges")
  ]);
  if (allId !== usageState.requestId || appState.tab !== "usage") return;

  const summary = results[0];
  usageState.summary = summary.status === "fulfilled" ? (summary.value || null) : null;
  usageState.summaryError = summary.status === "rejected" ? summary.reason : null;

  const reports = results[1];
  usageState.reports = reports.status === "fulfilled" ? (reports.value || null) : null;
  usageState.reportsError = reports.status === "rejected" ? reports.reason : null;

  const allowances = results[2];
  usageState.allowances = allowances.status === "fulfilled" ? (allowances.value || null) : null;
  usageState.allowancesError = allowances.status === "rejected" ? allowances.reason : null;

  // Fixed charges are optional: a 404/error is ignored silently and only
  // used when the allowances response did not already include them.
  const fixed = results[3];
  usageState.fixedCharges = fixed.status === "fulfilled" ? (fixed.value || null) : null;

  usageState.loading = false;
  usageState.loaded = true;
  renderUsage();
}

async function refreshUsageReports() {
  if (appState.tab !== "usage") return;
  const id = ++usageState.reportsRequestId;
  usageState.reportsLoading = true;
  renderUsage();
  try {
    const data = await api(usageReportsUrl());
    if (id !== usageState.reportsRequestId || appState.tab !== "usage") return;
    usageState.reports = data || null;
    usageState.reportsError = null;
  } catch (err) {
    if (id !== usageState.reportsRequestId || appState.tab !== "usage") return;
    usageState.reports = null;
    usageState.reportsError = err;
  }
  usageState.reportsLoading = false;
  if (id === usageState.reportsRequestId && appState.tab === "usage") renderUsage();
}

// ---- Usage tab: extraction helpers ---------------------------------------

export { USAGE_DIMENSIONS, USAGE_PERIODS, USAGE_WINDOW_LABELS, usageState, usageIsMissing, usageRetryNotice, usageAsObj, usagePickRaw, usagePickNumber, usageNanosScale, usageToNanosAmount, usageToAmount, usageMoneyList, usageCurrencyLabel, usagePickMoney, usageFmtAmount, usageMoneyHtml, usageFmtRatio, usageFmtCacheRate, usageFmtPercent, usageFmtTimestamp, usageHumanize, usageTitleCase, usageFactsSource, usageMetrics, usageCount, usageReportsUrl, showUsage, refreshUsageReports };
