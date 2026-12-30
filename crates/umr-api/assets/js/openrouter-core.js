import { api, badge, errHtml, esc, list, loading, requireValue } from "./core.js";
import { usageCurrencyLabel, usageFmtAmount, usageFmtTimestamp, usagePickRaw } from "./usage-core.js";

const OPENROUTER_BASE = "/api/v1/usage/openrouter";

const openRouterState = {
  loaded: false,
  loading: false,
  requestId: 0,
  connection: null,
  connectionError: null,
  credits: null,
  creditsError: null,
  purchases: null,
  purchasesError: null,
  reconcile: null,
  reconcileError: null,
  reconcileLoading: false,
  reconcileFrom: "",
  reconcileTo: "",
  activity: null,
  activityError: null,
  importFrom: "",
  importTo: "",
  syncLoading: false,
  syncError: null,
  syncResult: null,
  syncRequestId: 0,
  generationId: "",
  generationLoading: false,
  generationData: null,
  generationError: null
};

const OR_METRIC_DEFS = [
  { id: "activity", keys: ["activity_spend", "activity", "activity_usage", "activity_cost", "activity_total"] },
  { id: "generation", keys: ["generation_cost", "generations", "generation_recorded_cost", "recorded_cost", "generation_total"] },
  { id: "credits", keys: ["credits_consumed", "credits", "credits_usage", "credits_total"] },
  { id: "byok_estimated", keys: ["byok_estimated", "byok_estimate", "estimated_upstream", "estimated_upstream_cost"] },
  { id: "byok_actual", keys: ["byok_actual", "byok_actual_cost", "actual_upstream", "upstream_actual", "upstream_inference_cost"] },
  { id: "purchase_fees", keys: ["purchase_fees", "platform_fees", "platform_fee"] },
  { id: "purchases_charged", keys: ["purchases_total_charged", "total_charged", "purchases_charged"] },
  { id: "remaining", keys: ["remaining_balance", "remaining_credit", "remaining"] },
  { id: "total_spend", keys: ["total_spend", "total"] }
];

function orUnavailable(err) {
  return !!(err && (err.status === 404 || err.status === 405 || err.status === 501));
}

function orFirstKeyRaw(obj, keys) {
  if (!obj || typeof obj !== "object") return null;
  for (let i = 0; i < (keys || []).length; i++) {
    const k = keys[i];
    const v = obj[k];
    if (v !== undefined && v !== null && v !== "") return { key: k, raw: v };
  }
  return null;
}

function orMapHtml(map) {
  const keys = map && typeof map === "object" ? Object.keys(map).sort() : [];
  if (!keys.length) return "—";
  return '<span class="currency-list">' + keys.map(function (c) {
    return '<span class="currency-badge">' + esc(c) + " " + esc(usageFmtAmount(map[c])) + "</span>";
  }).join(" ") + "</span>";
}

function orMoneyToMap(raw, key, defaultCurrency) {
  const out = {};
  const defCur = usageCurrencyLabel(defaultCurrency || "unspecified");
  if (raw === null || raw === undefined || raw === "") return out;
  if (typeof raw === "number" || typeof raw === "string") {
    const n = Number(raw);
    if (!isFinite(n)) return out;
    const amt = key && /nanos/i.test(String(key)) ? n / 1e9 : n;
    out[defCur] = amt;
    return out;
  }
  if (Array.isArray(raw)) {
    raw.forEach(function (it) {
      if (!it || typeof it !== "object") return;
      let amt = null;
      if (it.nanos !== undefined) amt = Number(it.nanos) / 1e9;
      else if (it.amount_nanos !== undefined) amt = Number(it.amount_nanos) / 1e9;
      else if (it.amount !== undefined) amt = Number(it.amount);
      else if (it.value !== undefined) amt = Number(it.value);
      if (amt === null || !isFinite(amt)) return;
      const cur = usageCurrencyLabel(it.currency || defCur);
      out[cur] = (out[cur] || 0) + amt;
    });
    return out;
  }
  if (typeof raw === "object") {
    if (raw.by_currency && typeof raw.by_currency === "object") {
      return orMoneyToMap(raw.by_currency, "", defCur);
    }
    const hasAmt = raw.nanos !== undefined || raw.amount_nanos !== undefined || raw.amount !== undefined || raw.value !== undefined;
    if (hasAmt) {
      let amt = null;
      if (raw.nanos !== undefined) amt = Number(raw.nanos) / 1e9;
      else if (raw.amount_nanos !== undefined) amt = Number(raw.amount_nanos) / 1e9;
      else amt = Number(raw.amount !== undefined ? raw.amount : raw.value);
      if (!isFinite(amt)) return out;
      const cur = usageCurrencyLabel(raw.currency !== undefined ? raw.currency : defCur);
      out[cur] = amt;
      return out;
    }
    // Currency map { USD: 0.12, EUR: { nanos: ... } }.
    Object.keys(raw).forEach(function (k) {
      if (["nanos", "amount", "value", "amount_nanos", "by_currency", "currency"].indexOf(k) !== -1) return;
      const sub = orMoneyToMap(raw[k], key, k);
      Object.keys(sub).forEach(function (c) {
        out[c] = (out[c] || 0) + sub[c];
      });
    });
    return out;
  }
  return out;
}

function orMapAdd(a, b) {
  const out = {};
  [a || {}, b || {}].forEach(function (m) {
    Object.keys(m).forEach(function (c) {
      const n = Number(m[c]);
      if (!isFinite(n)) return;
      out[c] = (out[c] || 0) + n;
    });
  });
  return out;
}

function orRowMoney(row, keys, defaultCurrency) {
  if (!row || typeof row !== "object") return "—";
  const hit = orFirstKeyRaw(row, keys);
  if (!hit) return "—";
  const def = row.currency || row.currency_code || defaultCurrency || "unspecified";
  return orMapHtml(orMoneyToMap(hit.raw, hit.key, def));
}

function orNumText(v) {
  if (v === null || v === undefined || v === "") return "—";
  if (typeof v === "number" && isFinite(v)) return esc(String(v));
  const n = Number(v);
  if (isFinite(n)) return esc(String(n));
  return esc(String(v));
}

function orMs(v) {
  if (v === null || v === undefined || v === "") return "—";
  const n = Number(v);
  if (!isFinite(n)) return esc(String(v));
  return esc(String(Math.round(n * 10) / 10)) + " ms";
}

function orDateText(v) {
  if (v === null || v === undefined || v === "") return "—";
  const s = String(v).trim();
  if (/^\d{4}-\d{2}-\d{2}$/.test(s)) return esc(s);
  return esc(usageFmtTimestamp(v));
}

function orValueText(v) {
  if (v === undefined || v === null || v === "") return "—";
  if (Array.isArray(v)) return esc(v.map(function (x) { return String(x); }).join(", "));
  if (typeof v === "object") {
    const r = orRangeText(v);
    if (r) return esc(r);
    try {
      const s = JSON.stringify(v);
      return esc(s.length > 300 ? s.slice(0, 297) + "…" : s);
    } catch (_) { return "—"; }
  }
  return esc(String(v));
}

function orRangeText(value) {
  if (!value) return "";
  if (typeof value === "string") return value;
  if (Array.isArray(value)) return value.map(function (x) { return String(x); }).join(", ");
  if (typeof value === "object") {
    const from = usagePickRaw(value, ["from", "start", "start_date", "first"]);
    const to = usagePickRaw(value, ["to", "end", "end_date", "last"]);
    if (from !== undefined || to !== undefined) {
      return String(from === undefined ? "?" : from) + " → " + String(to === undefined ? "?" : to);
    }
  }
  return "";
}

function orNotice(err, label) {
  const missing = orUnavailable(err) || !!(err && /not available in this build yet/i.test(String(err.message || "")));
  if (missing) {
    return '<div class="notice notice-info usage-notice">' + esc(label) +
      " — OpenRouter integration is not available in this build yet.</div>";
  }
  return '<div class="notice notice-err usage-notice">Could not load ' + esc(label) + ": " +
    errHtml(err) + ' <button type="button" class="btn btn-sm" data-or-action="refresh-all">Retry</button></div>';
}

function orKvList(rows) {
  const body = (rows || []).map(function (r) {
    if (!r) return "";
    return '<div class="or-kv-row"><div class="or-kv-label">' + esc(r[0]) +
      '</div><div class="or-kv-value">' + r[1] + "</div></div>";
  }).join("");
  return '<div class="inset-group or-kv">' + body + "</div>";
}

function orScopeCell(scopes) {
  if (Array.isArray(scopes)) {
    if (!scopes.length) return "—";
    return scopes.map(function (s) {
      return '<span class="currency-badge">' + esc(String(s)) + "</span>";
    }).join(" ");
  }
  if (typeof scopes === "string" && scopes.trim()) {
    return '<span class="currency-badge">' + esc(scopes.trim()) + "</span>";
  }
  if (scopes && typeof scopes === "object") {
    const keys = Object.keys(scopes).filter(function (k) { return scopes[k]; });
    if (!keys.length) return "—";
    return keys.map(function (k) {
      return '<span class="currency-badge">' + esc(String(k)) + "</span>";
    }).join(" ");
  }
  return "—";
}

function orConnectionInfo(conn) {
  let src = conn && typeof conn === "object" ? conn : {};
  if (src.connection && typeof src.connection === "object") src = src.connection;
  const rawStatus = String(usagePickRaw(src, ["auth_status", "status", "state", "health", "auth"]) || "").toLowerCase();
  const ref = usagePickRaw(src, ["secret_ref", "credential_ref", "credential_reference", "ref"]);
  const configured = src.configured === true || !!ref;
  const revoked = src.revoked === true || !!usagePickRaw(src, ["revoked_at"]);
  let label = "Not connected";
  let kind = "muted";
  if (revoked || /revok/.test(rawStatus)) { label = "Revoked"; kind = "muted"; }
  else if (/insufficient|scope|forbidden|403/.test(rawStatus)) { label = "Insufficient scope"; kind = "err"; }
  else if (/unauth|invalid|denied|401/.test(rawStatus)) { label = "Unauthorized"; kind = "err"; }
  else if (/expired/.test(rawStatus)) { label = "Expired"; kind = "warn"; }
  else if (/missing/.test(rawStatus)) { label = "Missing key"; kind = "warn"; }
  else if (rawStatus === "ok" || /^(connected|valid|active|ready|healthy)/.test(rawStatus)) { label = "Connected"; kind = "ok"; }
  else if (/config|pending|unverified|not_verified/.test(rawStatus) || (configured && !rawStatus)) { label = "Configured"; kind = "info"; }
  else if (/unavailable|error|fail/.test(rawStatus)) { label = "Unavailable"; kind = "err"; }
  else if (configured) { label = "Configured"; kind = "info"; }
  return {
    label: label,
    kind: kind,
    configured: configured,
    revoked: revoked,
    ref: ref,
    keyKind: usagePickRaw(src, ["kind", "auth_kind", "key_kind", "credential_kind"]),
    scopes: usagePickRaw(src, ["scopes", "scope", "capabilities"]),
    lastChecked: usagePickRaw(src, ["last_checked", "last_verified_at", "verified_at", "checked_at"]),
    rotatedAt: usagePickRaw(src, ["rotated_at"]),
    lastError: usagePickRaw(src, ["last_error", "error"])
  };
}

async function orFetchStatus() {
  try {
    return await api(OPENROUTER_BASE + "/status");
  } catch (err) {
    if (err && (err.status === 404 || err.status === 405)) {
      return await api(OPENROUTER_BASE + "/connection");
    }
    throw err;
  }
}

async function orMutation(attempts, body) {
  let lastErr = null;
  for (let i = 0; i < attempts.length; i++) {
    try {
      return await api(attempts[i].path, { method: attempts[i].method, body: body });
    } catch (err) {
      lastErr = err;
      if (!err || (err.status !== 404 && err.status !== 405)) throw err;
    }
  }
  throw lastErr || new Error("OpenRouter connection API is not available in this build yet.");
}

function orValidateSecretRef(raw) {
  const s = requireValue(raw, "Secret reference");
  if (!/^(environment|keychain|store|file):[^\s]+$/i.test(s)) {
    throw new Error("Enter a secret reference like environment:OPENROUTER_API_KEY or keychain:umr/openrouter — raw API keys are never accepted in the UI.");
  }
  return s;
}

function orActivityUrl() {
  const params = [];
  if (openRouterState.importFrom) params.push("from=" + encodeURIComponent(openRouterState.importFrom));
  if (openRouterState.importTo) params.push("to=" + encodeURIComponent(openRouterState.importTo));
  return OPENROUTER_BASE + "/activity" + (params.length ? "?" + params.join("&") : "");
}

function orReconcileUrl() {
  const params = [];
  if (openRouterState.reconcileFrom) params.push("from=" + encodeURIComponent(openRouterState.reconcileFrom));
  if (openRouterState.reconcileTo) params.push("to=" + encodeURIComponent(openRouterState.reconcileTo));
  return OPENROUTER_BASE + "/reconcile" + (params.length ? "?" + params.join("&") : "");
}

export { OPENROUTER_BASE, openRouterState, OR_METRIC_DEFS, orUnavailable, orFirstKeyRaw, orMapHtml, orMoneyToMap, orMapAdd, orRowMoney, orNumText, orMs, orDateText, orValueText, orRangeText, orNotice, orKvList, orScopeCell, orConnectionInfo, orFetchStatus, orMutation, orValidateSecretRef, orActivityUrl, orReconcileUrl };
