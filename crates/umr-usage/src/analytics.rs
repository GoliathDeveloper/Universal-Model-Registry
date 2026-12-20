//! Analytics / reporting engine (Inc-6).
//!
//! Pure, deterministic aggregation over the canonical ledger:
//!
//! * **Dimensions:** overall, provider, model, coding agent, project,
//!   agent/subagent, session and task.
//! * **Periods:** daily, weekly (ISO, Monday start) and monthly buckets in
//!   **UTC**, always derived from `occurred_at` (never ingest time).
//! * **Facts vs inferred:** [`UsageFacts`] contains only measured/observed
//!   values; [`InferredMetrics`] contains explicitly labelled derived metrics
//!   (method + confidence + reason) and is `null` (never `0`) when there is no
//!   outcome/spend basis.
//! * **Currency safety:** every monetary total is a per-currency map
//!   ([`CurrencyTotals`]); currencies are never mixed and a null/blank currency
//!   lands in the `unspecified` bucket, never assumed USD.
//! * **Anti-double-count comparison:** [`compare_go_vs_openrouter`] reads each
//!   event once by its `billing_source`; combined spend is
//!   `actual PAYG spend + fixed charges` and excludes estimates/allowance
//!   equivalents.
//!
//! ## Metric definitions (binding)
//!
//! * `total_tokens = input_tokens + output_tokens`. Reasoning tokens are
//!   assumed to be a subset of output (same convention as `cost.rs` pricing —
//!   not double-counted) and cache read/write tokens are tracked as separate
//!   components; neither is added again to the request total.
//! * `input_output_ratio = input_tokens / output_tokens`, `None` when
//!   `output_tokens == 0` (missing/zero denominator is never fabricated).
//! * `cache_hit_rate = cache_read_tokens / (input_tokens + cache_read_tokens)`,
//!   `None` when the denominator is zero.
//! * `avg_duration_ms` is the arithmetic mean over events that reported a
//!   duration (`None` when no event reported one).
//! * `tokens_per_second` is aggregate throughput `total_tokens / (duration_ms
//!   / 1000)` when duration and tokens are both present; otherwise the mean
//!   of explicit per-event `tokens_per_second` values when any were reported;
//!   otherwise `None`.
//! * `allowance_consumption` is a flattened map of numeric leaves from each
//!   event's `allowance_consumption` JSON, keyed by dotted path, summed.
//! * Inferred monetary values (`cost_per_completed_task`,
//!   `opencode_go_effective_saving`) are expressed in **major currency units**
//!   (nanos / 1e9) with the currency named alongside; they are `None` with a
//!   reason when there is no completed-task outcome, no recorded spend, or
//!   more than one currency bucket.

use crate::cost::accounting_category;
use crate::event::{
    format_rfc3339_utc, parse_rfc3339_utc_epoch_secs, AllowanceSnapshot, BillingSource,
    FixedCharge, OutcomeKind, OutcomeRecord, UsageEvent,
};
use crate::money::{CurrencyTotals, UNSPECIFIED_CURRENCY};
use crate::store::{UsageQuery, UsageStore};
use crate::UsageError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Grouping dimension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dimension {
    Overall,
    Provider,
    Model,
    Agent,
    Project,
    AgentSubagent,
    Session,
    Task,
}

/// Time bucket period (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    Daily,
    Weekly,
    Monthly,
}

/// Inclusive date/time range filter.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DateRange {
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
}

/// Dimension filters applied to an aggregation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UsageFilters {
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub agent_instance_id: Option<String>,
    #[serde(default)]
    pub agent_role: Option<String>,
}

/// Routing key for agent/subagent grouping: the agent instance id when
/// present, otherwise the agent role, otherwise `None`.
fn agent_subagent_key(event: &UsageEvent) -> Option<String> {
    nonempty_opt(event.agent_instance_id.as_deref())
        .or_else(|| nonempty_opt(event.agent_role.as_deref()))
        .map(str::to_string)
}

fn nonempty_opt(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Outcome counts measured from recorded [`OutcomeRecord`] rows.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OutcomeSummary {
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub task_completed: u64,
    #[serde(default)]
    pub test_passed: u64,
    #[serde(default)]
    pub test_failed: u64,
    #[serde(default)]
    pub change_accepted: u64,
    #[serde(default)]
    pub retry: u64,
    #[serde(default)]
    pub human_intervention: u64,
    #[serde(default)]
    pub review_outcome: u64,
    /// Records explicitly flagged `is_inferred = true` (counted above but
    /// lowers inferred-metric confidence).
    #[serde(default)]
    pub inferred_records: u64,
    /// Counts keyed by `OutcomeKind::as_str` for forward compatibility.
    #[serde(default)]
    pub by_kind: BTreeMap<String, u64>,
}

impl OutcomeSummary {
    /// Number of completed tasks (measured `TaskCompleted` rows).
    pub fn completed_tasks(&self) -> u64 {
        self.task_completed
    }

    pub fn has_any(&self) -> bool {
        self.total > 0
    }
}

/// Aggregate measured outcome counts from outcome records.
pub fn outcome_summary(outcomes: &[OutcomeRecord]) -> OutcomeSummary {
    let mut summary = OutcomeSummary::default();
    for outcome in outcomes {
        summary.total += 1;
        match outcome.outcome_kind {
            OutcomeKind::TaskCompleted => summary.task_completed += 1,
            OutcomeKind::TestPassed => summary.test_passed += 1,
            OutcomeKind::TestFailed => summary.test_failed += 1,
            OutcomeKind::ChangeAccepted => summary.change_accepted += 1,
            OutcomeKind::Retry => summary.retry += 1,
            OutcomeKind::HumanIntervention => summary.human_intervention += 1,
            OutcomeKind::ReviewOutcome => summary.review_outcome += 1,
        }
        *summary
            .by_kind
            .entry(outcome.outcome_kind.as_str().to_string())
            .or_insert(0) += 1;
        if outcome.is_inferred {
            summary.inferred_records += 1;
        }
    }
    summary
}

/// Measured facts (never inferred).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageFacts {
    pub event_count: usize,
    pub request_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// `input_tokens + output_tokens` (see module docs; reasoning is assumed a
    /// subset of output and cache components are tracked separately).
    #[serde(default)]
    pub total_tokens: u64,
    pub input_output_ratio: Option<f64>,
    pub cache_hit_rate: Option<f64>,
    pub duration_ms: u64,
    #[serde(default)]
    pub avg_duration_ms: Option<f64>,
    #[serde(default)]
    pub tokens_per_second: Option<f64>,
    pub ttft_ms: u64,
    pub actual_spend: CurrencyTotals,
    pub estimated_list: CurrencyTotals,
    pub allowance_cost_equivalent: CurrencyTotals,
    /// Fixed subscription charges for this group/period (kept separate from
    /// per-request events).
    #[serde(default)]
    pub fixed_charges: CurrencyTotals,
    /// Flattened per-request allowance-consumption quantities (dotted JSON path
    /// keys, summed numeric leaves).
    #[serde(default)]
    pub allowance_consumption: BTreeMap<String, f64>,
    pub request_counts_by_category: BTreeMap<String, u64>,
    /// Measured outcome counts when outcome records are provided.
    #[serde(default)]
    pub outcomes: OutcomeSummary,
}

/// Inferred metrics (explicitly labelled; null + reason when no data).
///
/// Monetary inferred values are in major currency units (nanos / 1e9) with the
/// currency carried in the matching `*_currency` field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InferredMetrics {
    pub cost_per_completed_task: Option<f64>,
    pub requests_per_completed_task: Option<f64>,
    pub agent_productivity_score: Option<f64>,
    pub model_efficiency: Option<f64>,
    pub opencode_go_effective_saving: Option<f64>,
    pub method: String,
    pub confidence: String,
    pub reason: Option<String>,
    /// Currency of `cost_per_completed_task` when present.
    #[serde(default)]
    pub cost_per_completed_task_currency: Option<String>,
    /// Currency of `opencode_go_effective_saving` when present.
    #[serde(default)]
    pub opencode_go_effective_saving_currency: Option<String>,
}

impl InferredMetrics {
    fn unavailable(method: &str, confidence: &str, reason: impl Into<String>) -> Self {
        Self {
            cost_per_completed_task: None,
            requests_per_completed_task: None,
            agent_productivity_score: None,
            model_efficiency: None,
            opencode_go_effective_saving: None,
            method: method.to_string(),
            confidence: confidence.to_string(),
            reason: Some(reason.into()),
            cost_per_completed_task_currency: None,
            opencode_go_effective_saving_currency: None,
        }
    }
}

/// Explicit facts-vs-inferred wrapper for API/UI consumers that want a single
/// self-describing metric value. Measured facts are `Fact { value }`; derived
/// values are `Inferred { value, method, confidence, reason }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "provenance", rename_all = "snake_case")]
pub enum Metric<T> {
    Fact {
        value: T,
    },
    Inferred {
        value: Option<T>,
        method: String,
        confidence: String,
        #[serde(default)]
        reason: Option<String>,
    },
}

/// Aggregation result shape exposed by `/api/v1/usage/summary` in Inc-6.2.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSummary {
    pub facts: UsageFacts,
    pub inferred: InferredMetrics,
    /// Combined total spend per currency = `actual_spend + fixed_charges`.
    /// Estimates and allowance-equivalent list values are deliberately excluded.
    pub currency_totals: CurrencyTotals,
    #[serde(default)]
    pub allowance: Value,
}

/// One UTC period bucket within a dimension group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeriodBucket {
    pub period: Period,
    /// `YYYY-MM-DD` (daily), `YYYY-Www` ISO week (weekly), `YYYY-MM` (monthly);
    /// `"unknown"` when `occurred_at` was absent/unparseable.
    pub key: String,
    /// Inclusive bucket start (RFC3339 UTC); empty for unknown timestamps.
    pub start: String,
    /// Exclusive bucket end (RFC3339 UTC); empty for unknown timestamps.
    pub end: String,
    pub facts: UsageFacts,
    pub inferred: InferredMetrics,
}

/// Totals for one dimension value across all periods.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DimensionGroup {
    pub dimension: Dimension,
    /// `None` = overall or missing dimension value (never fabricated).
    pub key: Option<String>,
    pub facts: UsageFacts,
    pub inferred: InferredMetrics,
    pub periods: Vec<PeriodBucket>,
}

/// Full dimension/period aggregation report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AggregationReport {
    pub dimension: Dimension,
    pub period: Period,
    pub totals: UsageSummary,
    pub groups: Vec<DimensionGroup>,
}

/// One side of the Go-vs-OpenRouter comparison.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonSide {
    pub label: String,
    pub event_count: usize,
    pub request_count: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    /// Actual billed PAYG spend (OpenRouter side only; empty for Go side).
    pub actual_spend: CurrencyTotals,
    /// List-price equivalent (Go allowance value from `estimated_cost_nanos`;
    /// OpenRouter informational estimate, never added to combined spend).
    pub estimated_list_value: CurrencyTotals,
    /// Flattened per-request allowance consumption quantities (Go side).
    pub allowance_consumed: BTreeMap<String, f64>,
    /// Fixed charges for the period (Go side; separate from per-request).
    pub fixed_charges: CurrencyTotals,
}

/// Fixed charges grouped by billing period + currency (anti-double-count
/// detail: one sum per period, currencies separate).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedChargePeriod {
    pub period_start: Option<String>,
    pub period_end: Option<String>,
    pub currency: String,
    pub nanos: i64,
    pub charge_count: usize,
}

/// Go-vs-OpenRouter comparison report (anti-double-count, per currency).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub openrouter: ComparisonSide,
    pub opencode_go: ComparisonSide,
    /// Combined spend = OpenRouter actual PAYG spend + Go fixed charges.
    /// Estimates/allowance equivalents are excluded.
    pub total_spend: CurrencyTotals,
    /// `true` only when all compared monetary buckets share one explicit
    /// currency (and it is not `unspecified`).
    pub comparable: bool,
    pub warnings: Vec<String>,
    /// Inferred effective Go saving (`estimated_list_value - fixed_charges`).
    pub effective_saving: InferredMetrics,
    pub fixed_charges_by_period: Vec<FixedChargePeriod>,
    /// Latest allowance snapshots supplied to the `*_with_snapshots` variant.
    #[serde(default)]
    pub latest_allowance_snapshots: Vec<AllowanceSnapshot>,
}

/// Build a [`UsageQuery`] from range + filters.
pub fn build_query(range: Option<&DateRange>, filters: &UsageFilters, limit: usize) -> UsageQuery {
    UsageQuery {
        from: range.and_then(|r| r.from.clone()),
        to: range.and_then(|r| r.to.clone()),
        provider_id: filters.provider_id.clone(),
        model_id: filters.model_id.clone(),
        agent_id: filters.agent_id.clone(),
        project_id: filters.project_id.clone(),
        session_id: filters.session_id.clone(),
        task_id: filters.task_id.clone(),
        limit,
        ..UsageQuery::default()
    }
}

// ---------------------------------------------------------------------------
// UTC date/bucket helpers (no chrono dependency)
// ---------------------------------------------------------------------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn day_of_year(y: i64, m: i64, d: i64) -> i64 {
    let jan1 = days_from_civil(y, 1, 1);
    days_from_civil(y, m, d) - jan1 + 1
}

fn iso_week_from_day(days: i64) -> (i64, i64, i64) {
    // ISO weeks start Monday; weekday = 0 for Monday.
    let weekday = (days + 3).rem_euclid(7);
    let monday = days - weekday;
    let thursday = monday + 3;
    let (ty, tm, td) = civil_from_days(thursday);
    let week = (day_of_year(ty, tm, td) - 1) / 7 + 1;
    (ty, week, monday)
}

/// Compute `(bucket_key, start_rfc3339, end_rfc3339)` for a UTC epoch second.
fn period_bucket(period: Period, epoch_secs: i64) -> (String, String, String) {
    let days = epoch_secs.div_euclid(86_400);
    match period {
        Period::Daily => {
            let start = days * 86_400;
            let (y, m, d) = civil_from_days(days);
            (
                format!("{y:04}-{m:02}-{d:02}"),
                format_rfc3339_utc(start),
                format_rfc3339_utc((days + 1) * 86_400),
            )
        }
        Period::Weekly => {
            let (week_year, week, monday) = iso_week_from_day(days);
            (
                format!("{week_year:04}-W{week:02}"),
                format_rfc3339_utc(monday * 86_400),
                format_rfc3339_utc((monday + 7) * 86_400),
            )
        }
        Period::Monthly => {
            let (y, m, _) = civil_from_days(days);
            let start_day = days_from_civil(y, m, 1);
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            let end_day = days_from_civil(ny, nm, 1);
            (
                format!("{y:04}-{m:02}"),
                format_rfc3339_utc(start_day * 86_400),
                format_rfc3339_utc(end_day * 86_400),
            )
        }
    }
}

fn event_bucket(period: Period, event: &UsageEvent) -> (String, String, String) {
    match parse_rfc3339_utc_epoch_secs(&event.occurred_at) {
        Some(epoch) => period_bucket(period, epoch),
        None => ("unknown".to_string(), String::new(), String::new()),
    }
}

fn timestamp_in_range(ts: &str, range: Option<&DateRange>) -> bool {
    let Some(range) = range else {
        return true;
    };
    let Some(epoch) = parse_rfc3339_utc_epoch_secs(ts) else {
        return range.from.is_none() && range.to.is_none();
    };
    if let Some(from) = &range.from {
        match parse_rfc3339_utc_epoch_secs(from) {
            Some(bound) if epoch < bound => return false,
            None if ts < from.as_str() => return false,
            _ => {}
        }
    }
    if let Some(to) = &range.to {
        match parse_rfc3339_utc_epoch_secs(to) {
            Some(bound) if epoch > bound => return false,
            None if ts > to.as_str() => return false,
            _ => {}
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Facts accumulation
// ---------------------------------------------------------------------------

fn flatten_numeric_json(prefix: &str, value: &Value, out: &mut BTreeMap<String, f64>) {
    match value {
        Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    let key = if prefix.is_empty() { "value" } else { prefix };
                    *out.entry(key.to_string()).or_insert(0.0) += f;
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten_numeric_json(&path, v, out);
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                let path = format!("{prefix}.{i}");
                flatten_numeric_json(&path, v, out);
            }
        }
        _ => {}
    }
}

fn allocate_allowance_consumption(
    value: &Value,
    out: &mut BTreeMap<String, f64>,
    event_level: &mut BTreeMap<String, f64>,
) {
    flatten_numeric_json("", value, event_level);
    for (k, v) in event_level.iter() {
        *out.entry(k.clone()).or_insert(0.0) += *v;
    }
}

struct FactAccumulator {
    event_count: usize,
    request_count: u64,
    input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    duration_ms: u64,
    duration_samples: u64,
    ttft_ms: u64,
    explicit_tps_sum: f64,
    explicit_tps_samples: u64,
    request_counts_by_category: BTreeMap<String, u64>,
    actual_spend: CurrencyTotals,
    estimated_list: CurrencyTotals,
    allowance_cost_equivalent: CurrencyTotals,
    allowance_consumption: BTreeMap<String, f64>,
}

impl FactAccumulator {
    fn new() -> Self {
        Self {
            event_count: 0,
            request_count: 0,
            input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            duration_ms: 0,
            duration_samples: 0,
            ttft_ms: 0,
            explicit_tps_sum: 0.0,
            explicit_tps_samples: 0,
            request_counts_by_category: BTreeMap::new(),
            actual_spend: CurrencyTotals::new(),
            estimated_list: CurrencyTotals::new(),
            allowance_cost_equivalent: CurrencyTotals::new(),
            allowance_consumption: BTreeMap::new(),
        }
    }

    fn add(&mut self, event: &UsageEvent) {
        self.event_count += 1;
        self.request_count += u64::from(event.request_count);
        self.input_tokens += event.input_tokens.unwrap_or(0);
        self.output_tokens += event.output_tokens.unwrap_or(0);
        self.reasoning_tokens += event.reasoning_tokens.unwrap_or(0);
        self.cache_read_tokens += event.cache_read_tokens.unwrap_or(0);
        self.cache_write_tokens += event.cache_write_tokens.unwrap_or(0);
        if let Some(ms) = event.duration_ms {
            self.duration_ms += ms;
            self.duration_samples += 1;
        }
        if let Some(ms) = event.ttft_ms {
            self.ttft_ms += ms;
        }
        if let Some(tps) = event.tokens_per_second {
            if tps.is_finite() && tps >= 0.0 {
                self.explicit_tps_sum += tps;
                self.explicit_tps_samples += 1;
            }
        }
        let currency = event.currency.as_deref();
        if let Some(est) = event.estimated_cost_nanos {
            self.estimated_list.add_nanos(currency, est);
            if event.billing_source == BillingSource::SubscriptionAllowance {
                self.allowance_cost_equivalent.add_nanos(currency, est);
            }
        }
        if event.billing_source == BillingSource::PayAsYouGo {
            if let Some(actual) = event.actual_cost_nanos {
                self.actual_spend.add_nanos(currency, actual);
            }
        }
        let cat = accounting_category(event);
        let key = serde_json::to_value(cat)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("{cat:?}"));
        *self.request_counts_by_category.entry(key).or_insert(0) += u64::from(event.request_count);
        if let Some(allowance) = &event.allowance_consumption {
            let mut per_event = BTreeMap::new();
            allocate_allowance_consumption(
                allowance,
                &mut self.allowance_consumption,
                &mut per_event,
            );
        }
    }

    fn finish(&self, outcomes: OutcomeSummary, fixed_charges: CurrencyTotals) -> UsageFacts {
        let total_tokens = self.input_tokens.saturating_add(self.output_tokens);
        let input_output_ratio = if self.output_tokens > 0 {
            Some(self.input_tokens as f64 / self.output_tokens as f64)
        } else {
            None
        };
        let cache_denom = self.input_tokens.saturating_add(self.cache_read_tokens);
        let cache_hit_rate = if cache_denom > 0 {
            Some(self.cache_read_tokens as f64 / cache_denom as f64)
        } else {
            None
        };
        let avg_duration_ms = if self.duration_samples > 0 {
            Some(self.duration_ms as f64 / self.duration_samples as f64)
        } else {
            None
        };
        let tokens_per_second = if self.duration_ms > 0 && total_tokens > 0 {
            Some(total_tokens as f64 / (self.duration_ms as f64 / 1000.0))
        } else if self.explicit_tps_samples > 0 {
            Some(self.explicit_tps_sum / self.explicit_tps_samples as f64)
        } else {
            None
        };
        UsageFacts {
            event_count: self.event_count,
            request_count: self.request_count,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            reasoning_tokens: self.reasoning_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            total_tokens,
            input_output_ratio,
            cache_hit_rate,
            duration_ms: self.duration_ms,
            avg_duration_ms,
            tokens_per_second,
            ttft_ms: self.ttft_ms,
            actual_spend: self.actual_spend.clone(),
            estimated_list: self.estimated_list.clone(),
            allowance_cost_equivalent: self.allowance_cost_equivalent.clone(),
            fixed_charges,
            allowance_consumption: self.allowance_consumption.clone(),
            request_counts_by_category: self.request_counts_by_category.clone(),
            outcomes,
        }
    }
}

/// Compute measured facts from a slice of events (no outcomes/fixed charges).
pub fn facts_from_events(events: &[UsageEvent]) -> UsageFacts {
    facts_from_parts(events.iter(), &[], &CurrencyTotals::new())
}

fn facts_from_parts<'a>(
    events: impl IntoIterator<Item = &'a UsageEvent>,
    outcomes: &[OutcomeRecord],
    fixed_charges: &CurrencyTotals,
) -> UsageFacts {
    let mut acc = FactAccumulator::new();
    for event in events {
        acc.add(event);
    }
    acc.finish(outcome_summary(outcomes), fixed_charges.clone())
}

// ---------------------------------------------------------------------------
// Fixed charges / snapshots / outcomes helpers
// ---------------------------------------------------------------------------

fn fixed_charge_dedup_key(charge: &FixedCharge) -> String {
    if let Some(key) = nonempty_opt(charge.idempotency_key.as_deref()) {
        return format!("key:{key}");
    }
    if let Some(id) = nonempty_opt(Some(charge.id.as_str())) {
        return format!("id:{id}");
    }
    format!(
        "row:{}|{:?}|{:?}|{}|{}|{:?}|{}",
        charge.provider_id,
        charge.period_start,
        charge.period_end,
        charge.amount_nanos,
        charge.currency,
        charge.charge_kind,
        charge.recorded_at
    )
}

/// Sum fixed charges per currency, counting each distinct row once.
pub fn summarize_fixed_charges(charges: &[FixedCharge]) -> CurrencyTotals {
    let mut seen = BTreeSet::new();
    let mut totals = CurrencyTotals::new();
    for charge in charges {
        if !seen.insert(fixed_charge_dedup_key(charge)) {
            continue;
        }
        totals.add_nanos(Some(&charge.currency), charge.amount_nanos);
    }
    totals
}

fn fixed_charge_in_range(charge: &FixedCharge, range: Option<&DateRange>) -> bool {
    let Some(range) = range else {
        return true;
    };
    match (&charge.period_start, &charge.period_end) {
        (Some(start), Some(_)) => timestamp_in_range(start, Some(range)),
        _ => timestamp_in_range(&charge.recorded_at, Some(range)),
    }
}

fn latest_snapshots(snapshots: &[AllowanceSnapshot]) -> Vec<AllowanceSnapshot> {
    let mut latest: BTreeMap<(String, String), AllowanceSnapshot> = BTreeMap::new();
    for snap in snapshots {
        let key = (snap.provider_id.clone(), snap.window.as_str().to_string());
        let replace = latest
            .get(&key)
            .map(|existing| snap.observed_at > existing.observed_at)
            .unwrap_or(true);
        if replace {
            latest.insert(key, snap.clone());
        }
    }
    latest.into_values().collect()
}

fn allowance_json(
    allowance_per_request: &BTreeMap<String, f64>,
    snapshots: &[AllowanceSnapshot],
) -> Value {
    let latest = latest_snapshots(snapshots);
    if allowance_per_request.is_empty() && latest.is_empty() {
        return Value::Null;
    }
    let per_request = allowance_per_request
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::json!(v)))
        .collect::<serde_json::Map<_, _>>();
    let latest_values: Vec<Value> = latest
        .iter()
        .filter_map(|s| serde_json::to_value(s).ok())
        .collect();
    serde_json::json!({
        "per_request": Value::Object(per_request),
        "latest": latest_values,
    })
}

// ---------------------------------------------------------------------------
// Inferred metrics
// ---------------------------------------------------------------------------

const INFER_METHOD: &str = "outcomes-v1";
const COMPARISON_METHOD: &str = "comparison-v1";

/// Compute effective Go saving = allowance estimated list value − fixed charges.
/// Returns `(value_major_units, currency, reason_when_none)`.
fn compute_go_saving(
    go_estimated: &CurrencyTotals,
    go_fixed: &CurrencyTotals,
) -> (Option<f64>, Option<String>, Option<String>) {
    let mut keys: BTreeSet<&String> = BTreeSet::new();
    keys.extend(go_estimated.by_currency.keys());
    keys.extend(go_fixed.by_currency.keys());
    if keys.is_empty() {
        return (
            None,
            None,
            Some("no Go allowance list value or fixed-charge data recorded".to_string()),
        );
    }
    if keys.len() > 1 {
        let list = keys
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return (
            None,
            None,
            Some(format!(
                "multiple currencies present ({list}); Go saving requires a single currency"
            )),
        );
    }
    let currency = keys.iter().next().map(|s| (*s).clone()).unwrap_or_default();
    if currency == UNSPECIFIED_CURRENCY {
        return (
            None,
            Some(currency),
            Some("currency unspecified; cannot compute Go saving".to_string()),
        );
    }
    let estimated = go_estimated
        .by_currency
        .get(&currency)
        .map(|a| a.nanos)
        .unwrap_or(0);
    let fixed = go_fixed
        .by_currency
        .get(&currency)
        .map(|a| a.nanos)
        .unwrap_or(0);
    (
        Some((estimated - fixed) as f64 / 1_000_000_000.0),
        Some(currency),
        None,
    )
}

fn infer_metrics(facts: &UsageFacts) -> InferredMetrics {
    let completed = facts.outcomes.completed_tasks();
    let mut reasons: Vec<String> = Vec::new();
    let mut cost_per_task = None;
    let mut cost_currency = None;
    let mut requests_per_task = None;
    let mut productivity = None;
    let mut efficiency = None;

    if completed == 0 {
        reasons.push(
            "no completed-task outcomes recorded; outcome-derived inferred metrics unavailable"
                .to_string(),
        );
    } else {
        let mut total_spend = facts.actual_spend.clone();
        total_spend.merge(&facts.fixed_charges);
        match total_spend.by_currency.len() {
            0 => reasons.push("no recorded spend (actual or fixed) for cost per task".to_string()),
            1 => {
                let (currency, nanos) = total_spend
                    .by_currency
                    .iter()
                    .next()
                    .map(|(k, v)| (k.clone(), v.nanos))
                    .unwrap_or_default();
                cost_per_task = Some((nanos as f64 / 1_000_000_000.0) / completed as f64);
                cost_currency = Some(currency);
            }
            _ => reasons.push(
                "multiple currencies present; cost per task requires a single currency".to_string(),
            ),
        }

        if facts.request_count > 0 {
            requests_per_task = Some(facts.request_count as f64 / completed as f64);
            productivity = Some(completed as f64 / facts.request_count as f64);
        } else {
            reasons.push("no requests recorded; productivity metrics unavailable".to_string());
        }
        if facts.total_tokens > 0 {
            // Completed tasks per million total tokens.
            efficiency = Some(completed as f64 / (facts.total_tokens as f64 / 1_000_000.0));
        } else {
            reasons.push("no tokens recorded; model efficiency unavailable".to_string());
        }
    }

    let (saving, saving_currency, saving_reason) =
        compute_go_saving(&facts.allowance_cost_equivalent, &facts.fixed_charges);
    if let Some(reason) = saving_reason {
        reasons.push(reason);
    }

    let confidence = if completed == 0 {
        "unknown".to_string()
    } else if facts.outcomes.inferred_records > 0 {
        "low".to_string()
    } else {
        "medium".to_string()
    };
    let reason = if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    };
    InferredMetrics {
        cost_per_completed_task: cost_per_task,
        requests_per_completed_task: requests_per_task,
        agent_productivity_score: productivity,
        model_efficiency: efficiency,
        opencode_go_effective_saving: saving,
        method: INFER_METHOD.to_string(),
        confidence,
        reason,
        cost_per_completed_task_currency: cost_currency,
        opencode_go_effective_saving_currency: saving_currency,
    }
}

// ---------------------------------------------------------------------------
// Summary entry points
// ---------------------------------------------------------------------------

/// Build a complete [`UsageSummary`] from events plus optional outcome, fixed
/// charge and allowance-snapshot rows. Pure/deterministic.
pub fn summarize(
    events: &[UsageEvent],
    outcomes: &[OutcomeRecord],
    fixed_charges: &[FixedCharge],
    snapshots: &[AllowanceSnapshot],
) -> UsageSummary {
    let fixed_totals = summarize_fixed_charges(fixed_charges);
    let facts = facts_from_parts(events.iter(), outcomes, &fixed_totals);
    let inferred = infer_metrics(&facts);
    let mut currency_totals = facts.actual_spend.clone();
    currency_totals.merge(&facts.fixed_charges);
    let allowance = allowance_json(&facts.allowance_consumption, snapshots);
    UsageSummary {
        facts,
        inferred,
        currency_totals,
        allowance,
    }
}

// ---------------------------------------------------------------------------
// Filtering
// ---------------------------------------------------------------------------

fn matches_opt(filter: &Option<String>, value: &Option<String>) -> bool {
    match filter {
        None => true,
        Some(expected) => value.as_deref() == Some(expected.as_str()),
    }
}

fn event_matches_filters(event: &UsageEvent, filters: &UsageFilters) -> bool {
    matches_opt(&filters.provider_id, &event.provider_id)
        && matches_opt(&filters.model_id, &event.model_id)
        && matches_opt(&filters.agent_id, &event.agent_id)
        && matches_opt(&filters.project_id, &event.project_id)
        && matches_opt(&filters.session_id, &event.session_id)
        && matches_opt(&filters.task_id, &event.task_id)
        && matches_opt(&filters.agent_instance_id, &event.agent_instance_id)
        && matches_opt(&filters.agent_role, &event.agent_role)
}

fn outcome_matches_filters(outcome: &OutcomeRecord, filters: &UsageFilters) -> bool {
    matches_opt(&filters.project_id, &outcome.project_id)
        && matches_opt(&filters.session_id, &outcome.session_id)
        && matches_opt(&filters.task_id, &outcome.task_id)
        && filters.provider_id.is_none()
        && filters.model_id.is_none()
        && filters.agent_id.is_none()
        && filters.agent_instance_id.is_none()
        && filters.agent_role.is_none()
}

/// Filter events by inclusive range (`occurred_at`) and dimension filters.
pub fn filter_events<'a>(
    events: &'a [UsageEvent],
    range: Option<&DateRange>,
    filters: &UsageFilters,
) -> Vec<&'a UsageEvent> {
    events
        .iter()
        .filter(|e| timestamp_in_range(&e.occurred_at, range) && event_matches_filters(e, filters))
        .collect()
}

// ---------------------------------------------------------------------------
// Dimension / period aggregation
// ---------------------------------------------------------------------------

fn dimension_key(dimension: Dimension, event: &UsageEvent) -> Option<String> {
    match dimension {
        Dimension::Overall => None,
        Dimension::Provider => nonempty_opt(event.provider_id.as_deref()).map(str::to_string),
        Dimension::Model => nonempty_opt(event.model_id.as_deref()).map(str::to_string),
        Dimension::Agent => nonempty_opt(event.agent_id.as_deref()).map(str::to_string),
        Dimension::Project => nonempty_opt(event.project_id.as_deref()).map(str::to_string),
        Dimension::AgentSubagent => agent_subagent_key(event),
        Dimension::Session => nonempty_opt(event.session_id.as_deref()).map(str::to_string),
        Dimension::Task => nonempty_opt(event.task_id.as_deref()).map(str::to_string),
    }
}

fn outcome_matches_group(
    outcome: &OutcomeRecord,
    dimension: Dimension,
    key: &Option<String>,
) -> bool {
    match dimension {
        Dimension::Overall => true,
        Dimension::Project => {
            nonempty_opt(outcome.project_id.as_deref()).map(str::to_string) == *key
        }
        Dimension::Session => {
            nonempty_opt(outcome.session_id.as_deref()).map(str::to_string) == *key
        }
        Dimension::Task => nonempty_opt(outcome.task_id.as_deref()).map(str::to_string) == *key,
        Dimension::Provider | Dimension::Model | Dimension::Agent | Dimension::AgentSubagent => {
            false
        }
    }
}

fn charge_matches_group(charge: &FixedCharge, dimension: Dimension, key: &Option<String>) -> bool {
    match dimension {
        Dimension::Overall => true,
        Dimension::Provider => Some(charge.provider_id.trim().to_string()) == *key,
        _ => false,
    }
}

fn charge_bucket_key(period: Period, charge: &FixedCharge) -> String {
    let ts = charge
        .period_start
        .as_deref()
        .or(charge.period_end.as_deref())
        .unwrap_or(&charge.recorded_at);
    match parse_rfc3339_utc_epoch_secs(ts) {
        Some(epoch) => period_bucket(period, epoch).0,
        None => "unknown".to_string(),
    }
}

fn outcome_bucket_key(period: Period, outcome: &OutcomeRecord) -> String {
    match parse_rfc3339_utc_epoch_secs(&outcome.observed_at) {
        Some(epoch) => period_bucket(period, epoch).0,
        None => "unknown".to_string(),
    }
}

fn summarize_slice(
    events: &[&UsageEvent],
    outcomes: &[OutcomeRecord],
    fixed_charges: &[FixedCharge],
    snapshots: &[AllowanceSnapshot],
) -> UsageSummary {
    let fixed_totals = summarize_fixed_charges(fixed_charges);
    let facts = facts_from_parts(events.iter().copied(), outcomes, &fixed_totals);
    let inferred = infer_metrics(&facts);
    let mut currency_totals = facts.actual_spend.clone();
    currency_totals.merge(&facts.fixed_charges);
    let allowance = allowance_json(&facts.allowance_consumption, snapshots);
    UsageSummary {
        facts,
        inferred,
        currency_totals,
        allowance,
    }
}

/// Aggregate events by dimension and UTC period (no outcome/fixed/snapshot
/// context; inferred metrics are `null` with a reason).
pub fn aggregate_events(
    events: &[UsageEvent],
    dimension: Dimension,
    period: Period,
) -> AggregationReport {
    let all: Vec<&UsageEvent> = events.iter().collect();
    aggregate_refs(&all, &[], &[], &[], dimension, period)
}

/// Same as [`aggregate_events`] with outcome/fixed-charge/snapshot context
/// attributed to groups/periods where the dimension supports it (overall,
/// project/session/task outcomes; overall/provider fixed charges).
pub fn aggregate_events_with_context(
    events: &[UsageEvent],
    outcomes: &[OutcomeRecord],
    fixed_charges: &[FixedCharge],
    snapshots: &[AllowanceSnapshot],
    dimension: Dimension,
    period: Period,
) -> AggregationReport {
    let all: Vec<&UsageEvent> = events.iter().collect();
    aggregate_refs(&all, outcomes, fixed_charges, snapshots, dimension, period)
}

fn aggregate_refs(
    events: &[&UsageEvent],
    outcomes: &[OutcomeRecord],
    fixed_charges: &[FixedCharge],
    snapshots: &[AllowanceSnapshot],
    dimension: Dimension,
    period: Period,
) -> AggregationReport {
    let totals = summarize_slice(events, outcomes, fixed_charges, snapshots);

    let mut by_group: BTreeMap<Option<String>, Vec<&UsageEvent>> = BTreeMap::new();
    for event in events {
        by_group
            .entry(dimension_key(dimension, event))
            .or_default()
            .push(*event);
    }

    let mut groups = Vec::with_capacity(by_group.len());
    for (key, group_events) in by_group {
        let group_outcomes: Vec<OutcomeRecord> = outcomes
            .iter()
            .filter(|o| outcome_matches_group(o, dimension, &key))
            .cloned()
            .collect();
        let group_charges: Vec<FixedCharge> = fixed_charges
            .iter()
            .filter(|c| charge_matches_group(c, dimension, &key))
            .cloned()
            .collect();

        let group_summary =
            summarize_slice(&group_events, &group_outcomes, &group_charges, snapshots);

        let mut by_period: BTreeMap<(String, String, String), Vec<&UsageEvent>> = BTreeMap::new();
        for event in &group_events {
            by_period
                .entry(event_bucket(period, event))
                .or_default()
                .push(*event);
        }
        let mut periods = Vec::with_capacity(by_period.len());
        for ((bucket_key, start, end), bucket_events) in by_period {
            let bucket_outcomes: Vec<OutcomeRecord> = group_outcomes
                .iter()
                .filter(|o| outcome_bucket_key(period, o) == bucket_key)
                .cloned()
                .collect();
            let bucket_charges: Vec<FixedCharge> = group_charges
                .iter()
                .filter(|c| charge_bucket_key(period, c) == bucket_key)
                .cloned()
                .collect();
            let bucket_summary =
                summarize_slice(&bucket_events, &bucket_outcomes, &bucket_charges, snapshots);
            periods.push(PeriodBucket {
                period,
                key: bucket_key,
                start,
                end,
                facts: bucket_summary.facts,
                inferred: bucket_summary.inferred,
            });
        }

        groups.push(DimensionGroup {
            dimension,
            key,
            facts: group_summary.facts,
            inferred: group_summary.inferred,
            periods,
        });
    }

    AggregationReport {
        dimension,
        period,
        totals,
        groups,
    }
}

// ---------------------------------------------------------------------------
// Store-backed aggregation (Inc-6.1/6.2 boundary)
// ---------------------------------------------------------------------------

type StoreInputs = (
    Vec<UsageEvent>,
    Vec<OutcomeRecord>,
    Vec<FixedCharge>,
    Vec<AllowanceSnapshot>,
);
type FixedPeriodKey = (Option<String>, Option<String>, String);
type FixedPeriodAccum = (i64, usize);

fn load_store_inputs(
    store: &dyn UsageStore,
    range: Option<&DateRange>,
    filters: &UsageFilters,
) -> Result<StoreInputs, UsageError> {
    let query = build_query(range, filters, 1_000_000);
    let raw_events = store
        .query_events(&query)
        .map_err(|e| UsageError::Store(e.to_string()))?;
    let events: Vec<UsageEvent> = raw_events
        .into_iter()
        .filter(|e| timestamp_in_range(&e.occurred_at, range) && event_matches_filters(e, filters))
        .collect();
    let outcomes = store
        .list_outcomes(1_000_000)
        .map_err(|e| UsageError::Store(e.to_string()))?
        .into_iter()
        .filter(|o| {
            timestamp_in_range(&o.observed_at, range) && outcome_matches_filters(o, filters)
        })
        .collect();
    let fixed_charges = store
        .list_fixed_charges(filters.provider_id.as_deref(), 1_000_000)
        .map_err(|e| UsageError::Store(e.to_string()))?
        .into_iter()
        .filter(|c| fixed_charge_in_range(c, range))
        .collect();
    let snapshots = store
        .list_allowance_snapshots(filters.provider_id.as_deref(), None, 10_000)
        .map_err(|e| UsageError::Store(e.to_string()))?;
    Ok((events, outcomes, fixed_charges, snapshots))
}

/// Full store-backed aggregation report for the `/api/v1/usage/reports` route.
pub fn aggregate_report(
    store: &dyn UsageStore,
    dimension: Dimension,
    period: Period,
    range: Option<&DateRange>,
    filters: &UsageFilters,
) -> Result<AggregationReport, UsageError> {
    let (events, outcomes, fixed_charges, snapshots) = load_store_inputs(store, range, filters)?;
    Ok(aggregate_events_with_context(
        &events,
        &outcomes,
        &fixed_charges,
        &snapshots,
        dimension,
        period,
    ))
}

/// Store-backed summary (existing Inc-1 signature, completed in Inc-6).
pub fn aggregate(
    store: &dyn UsageStore,
    dimension: Dimension,
    period: Period,
    range: Option<&DateRange>,
    filters: &UsageFilters,
) -> Result<UsageSummary, UsageError> {
    let _ = (dimension, period);
    let (events, outcomes, fixed_charges, snapshots) = load_store_inputs(store, range, filters)?;
    Ok(summarize(&events, &outcomes, &fixed_charges, &snapshots))
}

// ---------------------------------------------------------------------------
// Go vs OpenRouter comparison
// ---------------------------------------------------------------------------

fn is_opencode_go_provider(provider_id: &str) -> bool {
    let id = provider_id.trim().to_ascii_lowercase();
    id == "go"
        || id.starts_with("opencode")
        || id.contains("opencode-go")
        || id.ends_with("-go")
        || id.ends_with("_go")
}

fn new_comparison_side(label: &str) -> ComparisonSide {
    ComparisonSide {
        label: label.to_string(),
        event_count: 0,
        request_count: 0,
        input_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        total_tokens: 0,
        actual_spend: CurrencyTotals::new(),
        estimated_list_value: CurrencyTotals::new(),
        allowance_consumed: BTreeMap::new(),
        fixed_charges: CurrencyTotals::new(),
    }
}

fn add_tokens(side: &mut ComparisonSide, event: &UsageEvent) {
    let input = event.input_tokens.unwrap_or(0);
    let output = event.output_tokens.unwrap_or(0);
    side.input_tokens += input;
    side.output_tokens += output;
    side.reasoning_tokens += event.reasoning_tokens.unwrap_or(0);
    side.cache_read_tokens += event.cache_read_tokens.unwrap_or(0);
    side.cache_write_tokens += event.cache_write_tokens.unwrap_or(0);
    side.total_tokens += input.saturating_add(output);
}

fn currency_comparability(
    sides: &[&ComparisonSide],
    total_spend: &CurrencyTotals,
) -> (bool, Vec<String>) {
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for side in sides {
        keys.extend(side.actual_spend.by_currency.keys().cloned());
        keys.extend(side.estimated_list_value.by_currency.keys().cloned());
        keys.extend(side.fixed_charges.by_currency.keys().cloned());
    }
    keys.extend(total_spend.by_currency.keys().cloned());
    if keys.is_empty() {
        return (true, Vec::new());
    }
    if keys.contains(UNSPECIFIED_CURRENCY) {
        return (
            false,
            vec![format!(
                "incomparable currencies: currency unspecified (buckets: {})",
                keys.iter().cloned().collect::<Vec<_>>().join(", ")
            )],
        );
    }
    if keys.len() > 1 {
        return (
            false,
            vec![format!(
                "incomparable currencies: {}",
                keys.iter().cloned().collect::<Vec<_>>().join(", ")
            )],
        );
    }
    (true, Vec::new())
}

/// Compare OpenCode Go subscription usage against OpenRouter pay-as-you-go.
///
/// Each event is assigned to exactly one side from its `billing_source`
/// (`SubscriptionAllowance` -> Go; `PayAsYouGo` -> OpenRouter). Estimates and
/// allowance equivalents never enter combined `total_spend`, which is
/// `actual PAYG spend + Go fixed charges`. Duplicate fixed-charge rows are
/// counted once. Currencies are kept separate; mixed currencies flip
/// `comparable` to `false` and emit a warning.
pub fn compare_go_vs_openrouter(
    events: &[UsageEvent],
    fixed_charges: &[FixedCharge],
) -> ComparisonReport {
    compare_with_snapshots(events, fixed_charges, &[])
}

/// Same as [`compare_go_vs_openrouter`] and attaches latest allowance
/// snapshots per provider/window.
pub fn compare_go_vs_openrouter_with_snapshots(
    events: &[UsageEvent],
    fixed_charges: &[FixedCharge],
    snapshots: &[AllowanceSnapshot],
) -> ComparisonReport {
    compare_with_snapshots(events, fixed_charges, snapshots)
}

fn compare_with_snapshots(
    events: &[UsageEvent],
    fixed_charges: &[FixedCharge],
    snapshots: &[AllowanceSnapshot],
) -> ComparisonReport {
    let mut openrouter = new_comparison_side("openrouter");
    let mut go = new_comparison_side("opencode_go");
    let mut warnings: Vec<String> = Vec::new();
    let mut sessions: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    let mut allowance_events_with_actual = 0_usize;

    for event in events {
        let session = nonempty_opt(event.session_id.as_deref()).map(str::to_string);
        match event.billing_source {
            BillingSource::SubscriptionAllowance => {
                go.event_count += 1;
                go.request_count += u64::from(event.request_count);
                add_tokens(&mut go, event);
                if let Some(est) = event.estimated_cost_nanos {
                    go.estimated_list_value
                        .add_nanos(event.currency.as_deref(), est);
                }
                if event.actual_cost_nanos.is_some() {
                    allowance_events_with_actual += 1;
                }
                if let Some(allowance) = &event.allowance_consumption {
                    let mut per_event = BTreeMap::new();
                    allocate_allowance_consumption(
                        allowance,
                        &mut go.allowance_consumed,
                        &mut per_event,
                    );
                }
                if let Some(id) = session {
                    sessions.entry(id).or_insert((false, false)).0 = true;
                }
            }
            BillingSource::PayAsYouGo => {
                openrouter.event_count += 1;
                openrouter.request_count += u64::from(event.request_count);
                add_tokens(&mut openrouter, event);
                if let Some(actual) = event.actual_cost_nanos {
                    openrouter
                        .actual_spend
                        .add_nanos(event.currency.as_deref(), actual);
                }
                if let Some(est) = event.estimated_cost_nanos {
                    openrouter
                        .estimated_list_value
                        .add_nanos(event.currency.as_deref(), est);
                }
                if let Some(id) = session {
                    sessions.entry(id).or_insert((false, false)).1 = true;
                }
            }
            BillingSource::SubscriptionFixed
            | BillingSource::FreeTier
            | BillingSource::Byok
            | BillingSource::Unknown => {}
        }
    }

    if allowance_events_with_actual > 0 {
        warnings.push(format!(
            "{allowance_events_with_actual} allowance-covered event(s) carried actual cost; excluded from actual spend (anti-double-count)"
        ));
    }

    // Fixed charges: dedupe by stable key, attribute Go-provider charges once.
    let mut seen_charges = BTreeSet::new();
    let mut periods: BTreeMap<FixedPeriodKey, FixedPeriodAccum> = BTreeMap::new();
    for charge in fixed_charges {
        if !is_opencode_go_provider(&charge.provider_id) {
            continue;
        }
        if !seen_charges.insert(fixed_charge_dedup_key(charge)) {
            continue;
        }
        let currency = charge.currency.trim().to_ascii_uppercase();
        go.fixed_charges
            .add_nanos(Some(&currency), charge.amount_nanos);
        let entry = periods
            .entry((
                charge.period_start.clone(),
                charge.period_end.clone(),
                currency,
            ))
            .or_insert((0, 0));
        entry.0 += charge.amount_nanos;
        entry.1 += 1;
    }
    let fixed_charges_by_period: Vec<FixedChargePeriod> = periods
        .into_iter()
        .map(
            |((period_start, period_end, currency), (nanos, charge_count))| FixedChargePeriod {
                period_start,
                period_end,
                currency,
                nanos,
                charge_count,
            },
        )
        .collect();

    let mut total_spend = openrouter.actual_spend.clone();
    total_spend.merge(&go.fixed_charges);

    for (session, (has_go, has_payg)) in &sessions {
        if *has_go && *has_payg {
            warnings.push(format!(
                "mixed usage in session {session}: both OpenCode Go allowance and OpenRouter PAYG requests; kept separate and not summed"
            ));
        }
    }

    let (comparable, mut currency_warnings) =
        currency_comparability(&[&openrouter, &go], &total_spend);
    warnings.append(&mut currency_warnings);

    let (mut saving, mut saving_currency, mut saving_reason) =
        compute_go_saving(&go.estimated_list_value, &go.fixed_charges);
    if !comparable {
        saving = None;
        saving_currency = None;
        saving_reason = Some(
            "incomparable currencies across comparison sides; effective saving not computed"
                .to_string(),
        );
    }
    let mut inferred = InferredMetrics::unavailable(
        COMPARISON_METHOD,
        if comparable && saving.is_some() {
            "low"
        } else {
            "unknown"
        },
        saving_reason
            .unwrap_or_else(|| "Go saving derived from list value and fixed charges".to_string()),
    );
    inferred.opencode_go_effective_saving = saving;
    inferred.opencode_go_effective_saving_currency = saving_currency;

    let latest = latest_snapshots(snapshots);
    ComparisonReport {
        openrouter,
        opencode_go: go,
        total_spend,
        comparable,
        warnings,
        effective_saving: inferred,
        fixed_charges_by_period,
        latest_allowance_snapshots: latest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{ChargeKind, CostConfidence};
    use serde_json::json;

    fn event(occurred_at: &str) -> UsageEvent {
        UsageEvent {
            occurred_at: occurred_at.into(),
            ..UsageEvent::default()
        }
    }

    fn outcome(kind: OutcomeKind, observed_at: &str) -> OutcomeRecord {
        OutcomeRecord {
            id: String::new(),
            idempotency_key: None,
            task_id: Some("T-1".into()),
            session_id: Some("S-1".into()),
            project_id: Some("P-1".into()),
            outcome_kind: kind,
            observed_at: observed_at.into(),
            source: "manual".into(),
            evidence_ref: None,
            is_inferred: false,
            confidence: Some(CostConfidence::High),
            metadata_json: None,
        }
    }

    fn fixed(amount_nanos: i64, currency: &str, period_start: &str) -> FixedCharge {
        FixedCharge {
            id: String::new(),
            idempotency_key: None,
            provider_id: "opencode-go".into(),
            period_start: Some(period_start.into()),
            period_end: Some("2027-01-01T00:00:00Z".into()),
            amount_nanos,
            currency: currency.into(),
            charge_kind: ChargeKind::SubscriptionFixed,
            source: Some("manual".into()),
            recorded_at: period_start.into(),
            notes: None,
            raw_source_json: None,
        }
    }

    #[test]
    fn ratio_and_cache_hit_math_and_nulls() {
        let event = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            input_tokens: Some(300),
            output_tokens: Some(100),
            cache_read_tokens: Some(100),
            request_count: 2,
            ..UsageEvent::default()
        };
        let facts = facts_from_events(std::slice::from_ref(&event));
        assert_eq!(facts.request_count, 2);
        assert_eq!(facts.total_tokens, 400);
        assert_eq!(facts.input_output_ratio, Some(3.0));
        assert_eq!(facts.cache_hit_rate, Some(0.25));

        let missing = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            ..UsageEvent::default()
        };
        let facts = facts_from_events(&[missing]);
        assert!(facts.input_output_ratio.is_none());
        assert!(facts.cache_hit_rate.is_none());
        assert_eq!(facts.event_count, 1);
        assert_eq!(facts.total_tokens, 0);
        assert!(facts.avg_duration_ms.is_none());
        assert!(facts.tokens_per_second.is_none());
    }

    #[test]
    fn duration_avg_and_tps_derivation() {
        let mut a = event("2026-12-20T10:00:00Z");
        a.input_tokens = Some(500);
        a.output_tokens = Some(500);
        a.duration_ms = Some(2000);
        let mut b = event("2026-12-20T11:00:00Z");
        b.input_tokens = Some(500);
        b.output_tokens = Some(500);
        b.duration_ms = None;
        let facts = facts_from_events(&[a, b]);
        assert_eq!(facts.duration_ms, 2000);
        assert_eq!(facts.avg_duration_ms, Some(2000.0));
        // 2000 total tokens over 2s measured duration.
        assert_eq!(facts.tokens_per_second, Some(1000.0));

        let mut explicit = event("2026-12-20T10:00:00Z");
        explicit.tokens_per_second = Some(42.0);
        let facts = facts_from_events(&[explicit]);
        assert_eq!(facts.tokens_per_second, Some(42.0));
    }

    #[test]
    fn period_bucket_keys_daily_weekly_monthly_utc() {
        // 2026-12-20 is a Sunday; ISO week is 2026-W51 (Mon 2026-12-14).
        let d = parse_rfc3339_utc_epoch_secs("2026-12-20T23:30:00Z").unwrap();
        let (key, start, end) = period_bucket(Period::Daily, d);
        assert_eq!(key, "2026-12-20");
        assert_eq!(start, "2026-12-20T00:00:00Z");
        assert_eq!(end, "2026-12-21T00:00:00Z");

        let (key, start, end) = period_bucket(Period::Weekly, d);
        assert_eq!(key, "2026-W51");
        assert_eq!(start, "2026-12-14T00:00:00Z");
        assert_eq!(end, "2026-12-21T00:00:00Z");

        let (key, start, end) = period_bucket(Period::Monthly, d);
        assert_eq!(key, "2026-12");
        assert_eq!(start, "2026-12-01T00:00:00Z");
        assert_eq!(end, "2027-01-01T00:00:00Z");

        // Year boundary week: 2025-12-29 Monday belongs to ISO week 2026-W01.
        let d = parse_rfc3339_utc_epoch_secs("2025-12-29T00:00:00Z").unwrap();
        assert_eq!(period_bucket(Period::Weekly, d).0, "2026-W01");

        // Month rollover.
        let d = parse_rfc3339_utc_epoch_secs("2026-12-31T23:59:59Z").unwrap();
        let (key, _, end) = period_bucket(Period::Monthly, d);
        assert_eq!(key, "2026-12");
        assert_eq!(end, "2027-01-01T00:00:00Z");
    }

    #[test]
    fn aggregate_dimensions_and_periods() {
        let mut a = event("2026-12-20T10:00:00Z");
        a.provider_id = Some("openrouter".into());
        a.model_id = Some("m1".into());
        a.agent_id = Some("pi".into());
        a.project_id = Some("p1".into());
        a.session_id = Some("s1".into());
        a.agent_instance_id = Some("sub-1".into());
        a.agent_role = Some("reviewer".into());
        a.task_id = Some("t1".into());
        a.input_tokens = Some(100);
        a.output_tokens = Some(50);
        a.request_count = 1;

        let mut b = event("2026-12-21T01:00:00Z");
        b.provider_id = Some("openrouter".into());
        b.model_id = Some("m2".into());
        b.agent_id = Some("opencode".into());
        b.project_id = Some("p2".into());
        b.session_id = Some("s2".into());
        b.agent_role = Some("coder".into());
        b.task_id = Some("t2".into());
        b.input_tokens = Some(200);
        b.output_tokens = Some(100);
        b.request_count = 1;

        let events = vec![a, b];

        // Overall daily: two buckets.
        let report = aggregate_events(&events, Dimension::Overall, Period::Daily);
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].key, None);
        assert_eq!(report.totals.facts.request_count, 2);
        assert_eq!(report.totals.facts.input_tokens, 300);
        assert_eq!(report.totals.facts.total_tokens, 450);
        assert_eq!(report.groups[0].periods.len(), 2);
        assert_eq!(report.groups[0].periods[0].key, "2026-12-20");
        assert_eq!(report.groups[0].periods[1].key, "2026-12-21");

        // Weekly: 2026-12-20 is ISO week 2026-W51, 2026-12-21 starts 2026-W52.
        let report = aggregate_events(&events, Dimension::Overall, Period::Weekly);
        assert_eq!(report.groups[0].periods.len(), 2);
        assert_eq!(report.groups[0].periods[0].key, "2026-W51");
        assert_eq!(report.groups[0].periods[1].key, "2026-W52");

        // Monthly: one bucket.
        let report = aggregate_events(&events, Dimension::Overall, Period::Monthly);
        assert_eq!(report.groups[0].periods.len(), 1);
        assert_eq!(report.groups[0].periods[0].key, "2026-12");

        // Per-dimension groups.
        let provider = aggregate_events(&events, Dimension::Provider, Period::Daily);
        assert_eq!(provider.groups.len(), 1);
        assert_eq!(provider.groups[0].key.as_deref(), Some("openrouter"));
        assert_eq!(provider.groups[0].facts.event_count, 2);

        let model = aggregate_events(&events, Dimension::Model, Period::Daily);
        assert_eq!(model.groups.len(), 2);
        assert_eq!(model.groups[0].key.as_deref(), Some("m1"));
        assert_eq!(model.groups[1].key.as_deref(), Some("m2"));

        let agent = aggregate_events(&events, Dimension::Agent, Period::Daily);
        assert_eq!(agent.groups.len(), 2);

        let project = aggregate_events(&events, Dimension::Project, Period::Daily);
        assert_eq!(project.groups.len(), 2);

        let session = aggregate_events(&events, Dimension::Session, Period::Daily);
        assert_eq!(session.groups.len(), 2);

        let task = aggregate_events(&events, Dimension::Task, Period::Daily);
        assert_eq!(task.groups.len(), 2);

        let subagent = aggregate_events(&events, Dimension::AgentSubagent, Period::Daily);
        assert_eq!(subagent.groups.len(), 2);
        let subagent_keys: Vec<&str> = subagent
            .groups
            .iter()
            .filter_map(|g| g.key.as_deref())
            .collect();
        assert!(subagent_keys.contains(&"sub-1"));
        assert!(subagent_keys.contains(&"coder"));
    }

    #[test]
    fn delayed_event_bucketed_by_occurred_at_not_ingested_at() {
        let mut delayed = event("2026-12-19T23:59:59Z");
        delayed.ingested_at = "2026-12-21T12:00:00Z".into();
        let report = aggregate_events(&[delayed], Dimension::Overall, Period::Daily);
        assert_eq!(report.groups[0].periods[0].key, "2026-12-19");
        assert_eq!(report.groups[0].periods[0].start, "2026-12-19T00:00:00Z");
    }

    #[test]
    fn empty_input_yields_empty_report_not_error() {
        let report = aggregate_events(&[], Dimension::Overall, Period::Daily);
        assert_eq!(report.totals.facts.event_count, 0);
        assert!(report.totals.facts.actual_spend.is_empty());
        assert!(report.groups.is_empty());
        assert!(report.totals.inferred.cost_per_completed_task.is_none());
        assert!(report.totals.inferred.reason.is_some());
    }

    #[test]
    fn currency_separation_and_unspecified_bucket() {
        let mut usd = event("2026-12-20T10:00:00Z");
        usd.billing_source = BillingSource::PayAsYouGo;
        usd.actual_cost_nanos = Some(1_000_000_000);
        usd.estimated_cost_nanos = Some(2_000_000_000);
        usd.currency = Some("USD".into());

        let mut eur = event("2026-12-20T10:00:00Z");
        eur.billing_source = BillingSource::PayAsYouGo;
        eur.actual_cost_nanos = Some(3_000_000_000);
        eur.estimated_cost_nanos = Some(4_000_000_000);
        eur.currency = Some("EUR".into());

        let mut unspecified = event("2026-12-20T10:00:00Z");
        unspecified.billing_source = BillingSource::PayAsYouGo;
        unspecified.actual_cost_nanos = Some(500);
        unspecified.currency = None;

        let summary = summarize(&[usd, eur, unspecified], &[], &[], &[]);
        assert_eq!(summary.facts.actual_spend.by_currency.len(), 3);
        assert_eq!(
            summary.facts.actual_spend.get("USD").unwrap().nanos,
            1_000_000_000
        );
        assert_eq!(
            summary.facts.actual_spend.get("EUR").unwrap().nanos,
            3_000_000_000
        );
        assert_eq!(
            summary
                .facts
                .actual_spend
                .get(UNSPECIFIED_CURRENCY)
                .unwrap()
                .nanos,
            500
        );
        assert!(summary.facts.actual_spend.get("USD").unwrap().nanos != 4_000_000_000);
        assert_eq!(summary.currency_totals.by_currency.len(), 3);
    }

    #[test]
    fn facts_vs_inferred_without_outcomes_nulls_and_reason() {
        let mut e = event("2026-12-20T10:00:00Z");
        e.billing_source = BillingSource::PayAsYouGo;
        e.actual_cost_nanos = Some(5_000_000_000);
        e.currency = Some("USD".into());
        e.input_tokens = Some(1000);
        e.output_tokens = Some(500);
        e.request_count = 4;

        let summary = summarize(&[e], &[], &[], &[]);
        assert_eq!(summary.facts.request_count, 4);
        assert!(summary.inferred.cost_per_completed_task.is_none());
        assert!(summary.inferred.requests_per_completed_task.is_none());
        assert!(summary.inferred.agent_productivity_score.is_none());
        assert!(summary.inferred.model_efficiency.is_none());
        assert_eq!(summary.inferred.confidence, "unknown");
        assert!(summary.inferred.reason.is_some());
        assert_eq!(summary.inferred.method, INFER_METHOD);
        assert!(summary.facts.outcomes.total == 0);
    }

    #[test]
    fn facts_vs_inferred_with_outcomes_and_method_confidence() {
        let mut e = event("2026-12-20T10:00:00Z");
        e.billing_source = BillingSource::PayAsYouGo;
        e.actual_cost_nanos = Some(8_000_000_000); // $8
        e.currency = Some("USD".into());
        e.input_tokens = Some(1_000_000);
        e.output_tokens = Some(1_000_000);
        e.request_count = 4;

        let outcomes = vec![
            outcome(OutcomeKind::TaskCompleted, "2026-12-20T10:05:00Z"),
            outcome(OutcomeKind::TaskCompleted, "2026-12-20T10:06:00Z"),
            outcome(OutcomeKind::Retry, "2026-12-20T10:07:00Z"),
            outcome(OutcomeKind::TestPassed, "2026-12-20T10:08:00Z"),
        ];
        let fixed = vec![fixed(2_000_000_000, "USD", "2026-12-01T00:00:00Z")];
        let summary = summarize(&[e], &outcomes, &fixed, &[]);

        assert_eq!(summary.facts.outcomes.task_completed, 2);
        assert_eq!(summary.facts.outcomes.retry, 1);
        assert_eq!(summary.facts.outcomes.test_passed, 1);
        assert_eq!(summary.facts.outcomes.total, 4);
        // total spend = 8 actual + 2 fixed = $10 / 2 tasks = $5.
        assert_eq!(summary.inferred.cost_per_completed_task, Some(5.0));
        assert_eq!(
            summary.inferred.cost_per_completed_task_currency.as_deref(),
            Some("USD")
        );
        assert_eq!(summary.inferred.requests_per_completed_task, Some(2.0));
        assert_eq!(summary.inferred.agent_productivity_score, Some(0.5));
        // 2 tasks / 2M tokens = 1 task per 1M tokens.
        assert_eq!(summary.inferred.model_efficiency, Some(1.0));
        assert_eq!(summary.inferred.confidence, "medium");
        assert_eq!(summary.inferred.method, INFER_METHOD);
        // total spend = actual + fixed (excludes estimates).
        assert_eq!(
            summary.currency_totals.get("USD").unwrap().nanos,
            10_000_000_000
        );
    }

    #[test]
    fn outcome_attribution_in_group_and_period_reports() {
        let mut e = event("2026-12-20T10:00:00Z");
        e.project_id = Some("P-1".into());
        e.billing_source = BillingSource::PayAsYouGo;
        e.actual_cost_nanos = Some(1_000_000_000);
        e.currency = Some("USD".into());
        let e2 = {
            let mut other = event("2026-12-20T11:00:00Z");
            other.project_id = Some("P-2".into());
            other
        };
        let outcomes = vec![outcome(OutcomeKind::TaskCompleted, "2026-12-20T10:30:00Z")];
        let report = aggregate_events_with_context(
            &[e, e2],
            &outcomes,
            &[],
            &[],
            Dimension::Project,
            Period::Daily,
        );
        let p1 = report
            .groups
            .iter()
            .find(|g| g.key.as_deref() == Some("P-1"))
            .unwrap();
        let p2 = report
            .groups
            .iter()
            .find(|g| g.key.as_deref() == Some("P-2"))
            .unwrap();
        assert_eq!(p1.facts.outcomes.task_completed, 1);
        assert_eq!(p1.inferred.cost_per_completed_task, Some(1.0));
        assert_eq!(p1.periods[0].inferred.cost_per_completed_task, Some(1.0));
        assert_eq!(p2.facts.outcomes.task_completed, 0);
        assert!(p2.inferred.cost_per_completed_task.is_none());
        assert_eq!(report.totals.facts.outcomes.task_completed, 1);
    }

    #[test]
    fn go_vs_openrouter_anti_double_count_and_fixed_once() {
        // Go allowance request: estimated list $0.30, no actual spend.
        let mut go = event("2026-12-20T10:00:00Z");
        go.session_id = Some("go-session".into());
        go.billing_source = BillingSource::SubscriptionAllowance;
        go.estimated_cost_nanos = Some(300_000_000);
        go.actual_cost_nanos = None;
        go.currency = Some("USD".into());
        go.request_count = 1;
        go.allowance_consumption = Some(json!({"requests": 1, "tokens": {"input": 100}}));

        // OpenRouter PAYG request: actual $0.10, estimate $0.12.
        let mut or = event("2026-12-20T10:01:00Z");
        or.session_id = Some("or-session".into());
        or.billing_source = BillingSource::PayAsYouGo;
        or.actual_cost_nanos = Some(100_000_000);
        or.estimated_cost_nanos = Some(120_000_000);
        or.currency = Some("USD".into());
        or.request_count = 1;

        let fixed_charge = fixed(25_000_000_000, "USD", "2026-12-01T00:00:00Z");
        let report = compare_go_vs_openrouter(&[go, or], std::slice::from_ref(&fixed_charge));

        assert_eq!(report.opencode_go.request_count, 1);
        assert_eq!(report.openrouter.request_count, 1);
        // Go actual spend is empty; allowance is in estimated list value only.
        assert!(report.opencode_go.actual_spend.is_empty());
        assert_eq!(
            report
                .opencode_go
                .estimated_list_value
                .get("USD")
                .unwrap()
                .nanos,
            300_000_000
        );
        assert_eq!(
            report.opencode_go.allowance_consumed.get("requests"),
            Some(&1.0)
        );
        // Fixed charge counted once.
        assert_eq!(
            report.opencode_go.fixed_charges.get("USD").unwrap().nanos,
            25_000_000_000
        );
        // Combined total = actual PAYG + fixed, excludes estimates.
        assert_eq!(report.total_spend.get("USD").unwrap().nanos, 25_100_000_000);
        assert_eq!(report.total_spend.by_currency.len(), 1);
        // Effective saving = estimated list (0.30) - fixed (25.0) = -24.7.
        assert_eq!(
            report.effective_saving.opencode_go_effective_saving,
            Some(-24.7)
        );
        assert_eq!(report.fixed_charges_by_period.len(), 1);
        assert_eq!(report.fixed_charges_by_period[0].charge_count, 1);
        assert!(report.comparable);
        assert!(report.warnings.is_empty());

        // Duplicate fixed charge row (same key/id) counted once.
        let mut dup = fixed_charge.clone();
        dup.id = "same".into();
        let mut dup2 = dup.clone();
        dup2.idempotency_key = Some("k".into());
        let mut dup3 = dup2.clone();
        dup3.id = "other".into();
        let report = compare_go_vs_openrouter(&[], &[dup2, dup3]);
        assert_eq!(
            report.opencode_go.fixed_charges.get("USD").unwrap().nanos,
            25_000_000_000
        );
        let _ = dup;
    }

    #[test]
    fn go_vs_openrouter_mixed_currency_warning_and_mixed_session() {
        let mut go = event("2026-12-20T10:00:00Z");
        go.session_id = Some("shared".into());
        go.billing_source = BillingSource::SubscriptionAllowance;
        go.estimated_cost_nanos = Some(1_000_000_000);
        go.currency = Some("EUR".into());

        let mut or = event("2026-12-20T10:00:00Z");
        or.session_id = Some("shared".into());
        or.billing_source = BillingSource::PayAsYouGo;
        or.actual_cost_nanos = Some(1_000_000_000);
        or.currency = Some("USD".into());

        let report = compare_go_vs_openrouter(&[go, or], &[]);
        assert!(!report.comparable);
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("incomparable currencies")));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("mixed usage in session shared")));
        // Buckets stayed separate.
        assert_eq!(report.total_spend.get("USD").unwrap().nanos, 1_000_000_000);
        assert!(report.total_spend.get("EUR").is_none());
        assert!(report
            .effective_saving
            .opencode_go_effective_saving
            .is_none());
    }

    #[test]
    fn go_saving_in_summary_and_allowance_json() {
        let mut go = event("2026-12-20T10:00:00Z");
        go.billing_source = BillingSource::SubscriptionAllowance;
        go.estimated_cost_nanos = Some(3_000_000_000);
        go.currency = Some("USD".into());
        go.allowance_consumption = Some(json!({"requests": 2}));

        let snap = AllowanceSnapshot {
            id: "s1".into(),
            idempotency_key: None,
            provider_id: "opencode-go".into(),
            window: crate::event::AllowanceWindow::Weekly,
            percent_consumed: 6.0,
            resets_at: None,
            status: Some("ok".into()),
            rate_limit_status: None,
            observed_at: "2026-12-20T10:00:00Z".into(),
            adapter_id: "opencode-go".into(),
            raw_source_json: None,
        };
        let fixed = vec![fixed(1_000_000_000, "USD", "2026-12-01T00:00:00Z")];
        let summary = summarize(&[go], &[], &fixed, &[snap]);
        assert_eq!(summary.inferred.opencode_go_effective_saving, Some(2.0));
        assert_eq!(
            summary
                .inferred
                .opencode_go_effective_saving_currency
                .as_deref(),
            Some("USD")
        );
        // Estimate excluded from total spend, fixed included.
        assert_eq!(
            summary.currency_totals.get("USD").unwrap().nanos,
            1_000_000_000
        );
        assert_eq!(
            summary.facts.allowance_consumption.get("requests"),
            Some(&2.0)
        );
        let allowance = summary.allowance;
        assert_eq!(allowance["per_request"]["requests"], 2.0);
        assert_eq!(allowance["latest"][0]["provider_id"], "opencode-go");
    }

    #[test]
    fn filter_events_by_range_and_subagent_fields() {
        let mut a = event("2026-12-20T10:00:00Z");
        a.agent_role = Some("reviewer".into());
        a.provider_id = Some("p".into());
        let mut b = event("2026-12-21T10:00:00Z");
        b.agent_role = Some("coder".into());
        b.provider_id = Some("p".into());
        let range = DateRange {
            from: Some("2026-12-20T00:00:00Z".into()),
            to: Some("2026-12-20T23:59:59Z".into()),
        };
        let filters = UsageFilters::default();
        let events = [a, b];
        let filtered = filter_events(&events, Some(&range), &filters);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].occurred_at, "2026-12-20T10:00:00Z");

        let filters = UsageFilters {
            agent_role: Some("reviewer".into()),
            ..UsageFilters::default()
        };
        let mut c = event("2026-12-20T10:00:00Z");
        c.agent_role = Some("reviewer".into());
        let events = [event("2026-12-20T10:00:00Z"), c];
        let filtered = filter_events(&events, None, &filters);
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn report_serializes_roundtrip() {
        let mut e = event("2026-12-20T10:99:00Z"); // invalid time -> unknown bucket
        e.occurred_at = "bad".into();
        let report = aggregate_events(&[e], Dimension::Overall, Period::Daily);
        assert_eq!(report.groups[0].periods[0].key, "unknown");
        let json = serde_json::to_value(&report).unwrap();
        let back: AggregationReport = serde_json::from_value(json).unwrap();
        assert_eq!(back, report);
    }
}
