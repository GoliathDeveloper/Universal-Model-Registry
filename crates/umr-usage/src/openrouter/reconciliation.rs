//! OpenRouter reconciliation report engine (OR-5.2).
//!
//! Pure function over store queries (no network, no I/O) comparing:
//!
//! * `/activity` daily aggregates (`usage` credits spent, `byok_usage_inference`,
//!   provider aggregate `requests`/tokens) — explicitly aggregate-only;
//! * generation-level recorded costs from canonical ledger events and
//!   `openrouter_generation_links` (PAYG actual, BYOK actual/estimated,
//!   linked/pending/missing link counts);
//! * latest `/credits` snapshot (`total_credits`, `total_usage`, grants,
//!   remaining balance — lifetime totals, flagged as period mismatch when they
//!   differ from range consumption);
//! * externally recorded purchases + fees (prepaid cash flow / asset — **never**
//!   summed with inference expense);
//! * optional `/key` counters snapshot for evidence only.
//!
//! Anti-double-count financial totals (binding, doc 17 §5.4):
//! `total_inference_expense = credits_consumed + byok_actual` (per currency,
//! excluding purchases, estimates and remaining balance); `purchases_total_charged`
//! (`credit_amount + platform_fee`), `purchase_fees`, `remaining_credit_balance`
//! stay separate columns. Estimates are informational only. Currencies are never
//! converted or summed across buckets; a null currency lands in `unspecified`.
//!
//! Discrepancy classification ([`DiscrepancyKind`]): `Rounding`,
//! `IncompleteImport`, `DelayedRecords`, `PeriodMismatch`, `ScopeMismatch`,
//! `CurrencyMismatch`, `MissingActivityWindow`, `MissingGenerationLink`,
//! `Unknown`, each with evidence, per-currency amount and tolerance.
//! `balanced` is only `true` when there are no discrepancies, all requested
//! activity coverage is present and no generation links are unresolved.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::analytics::{compare_go_vs_openrouter, ComparisonReport, DateRange};
use crate::event::{is_valid_rfc3339_utc, FixedCharge, UsageEvent};
use crate::money::{normalize_currency_key, CurrencyAmount, CurrencyTotals};
use crate::openrouter::util::{
    completed_activity_window, date_in_optional_range, date_prefix, expand_date_range,
    is_valid_date, utc_day_from_timestamp, OPENROUTER_ACTIVITY_WINDOW_DAYS,
};
use crate::openrouter::{
    OpenRouterCreditsSnapshot, OpenRouterGenerationLink, OpenRouterKeySnapshot,
    OpenRouterServiceError, OpenRouterServiceResult, OpenRouterStore, OPENROUTER_PROVIDER_ID,
};
use crate::store::{UsageQuery, UsageStore};

/// Default absolute rounding tolerance per currency comparison: 0.001 currency
/// units (1_000_000 nanos) covering micro-dollar rounding in aggregates.
pub const DEFAULT_RECONCILIATION_TOLERANCE_NANOS: i64 = 1_000_000;

/// Input coverage metadata from a prior activity import run (optional; when
/// absent coverage is inferred from stored aggregates + the current UTC clock).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivityCoverageInput {
    pub requested_dates: Vec<String>,
    pub imported_dates: Vec<String>,
    pub failed_dates: Vec<String>,
    pub out_of_window_dates: Vec<String>,
}

/// Reconciliation request (date range + optional scope filter + tolerance).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReconciliationRequest {
    pub range: DateRange,
    pub workspace_id: Option<String>,
    pub api_key_hash: Option<String>,
    pub activity_coverage: Option<ActivityCoverageInput>,
    /// Absolute rounding tolerance in nanos; defaults to
    /// [`DEFAULT_RECONCILIATION_TOLERANCE_NANOS`].
    pub tolerance_nanos: Option<i64>,
}

impl ReconciliationRequest {
    pub fn for_range(from: Option<&str>, to: Option<&str>) -> Self {
        Self {
            range: DateRange {
                from: from.map(str::to_string),
                to: to.map(str::to_string),
            },
            ..Self::default()
        }
    }
}

/// Discrepancy cause classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscrepancyKind {
    Rounding,
    IncompleteImport,
    DelayedRecords,
    PeriodMismatch,
    ScopeMismatch,
    MissingActivityWindow,
    MissingGenerationLink,
    CurrencyMismatch,
    Unknown,
}

/// One classified discrepancy with per-currency amount, tolerance and evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discrepancy {
    pub kind: DiscrepancyKind,
    /// Signed difference `left - right` in nanos for one currency bucket.
    pub amount: CurrencyAmount,
    pub tolerance_nanos: i64,
    pub evidence: String,
    pub section: String,
}

/// Activity coverage summary.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivityCoverage {
    pub api_window_start: String,
    pub api_window_end: String,
    pub requested_dates: Vec<String>,
    pub imported_dates: Vec<String>,
    pub missing_dates: Vec<String>,
    pub failed_dates: Vec<String>,
    pub out_of_window_dates: Vec<String>,
    pub complete: bool,
}

/// `/activity` aggregate section (never request-level data).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ActivitySection {
    pub row_count: usize,
    pub dates: Vec<String>,
    pub coverage: ActivityCoverage,
    /// Sum of `/activity` `usage` (USD credits spent) in the range.
    pub credits_used: CurrencyTotals,
    /// Sum of `/activity` `byok_usage_inference` (BYOK estimate, separate).
    pub byok_usage_inference: CurrencyTotals,
    /// Provider-reported aggregate request count (not a ledger row count).
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_tokens: u64,
    /// Always `true`: activity rows are provider aggregates.
    pub is_aggregate_only: bool,
}

/// Generation-level ledger/link section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GenerationSection {
    pub event_count: usize,
    pub request_count: u64,
    pub linked_links: usize,
    pub pending_links: usize,
    pub missing_links: usize,
    pub error_links: usize,
    /// PAYG actual spend from canonical events (expense).
    pub payg_actual: CurrencyTotals,
    /// PAYG informational estimates from events (never spend).
    pub payg_estimated: CurrencyTotals,
    /// BYOK actual upstream cost from events (explicit only, expense).
    pub byok_actual: CurrencyTotals,
    /// BYOK estimated upstream cost from events (informational).
    pub byok_estimated: CurrencyTotals,
    /// Link-side OpenRouter charges (`actual_cost_nanos`, evidence only).
    pub link_credits_charges: CurrencyTotals,
    /// Link-side explicit upstream actual cost (BYOK, evidence only).
    pub link_upstream_actual: CurrencyTotals,
    /// Link-side estimated upstream market cost (informational).
    pub link_estimated_upstream: CurrencyTotals,
}

/// `/credits` snapshot section (lifetime account totals).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CreditsSection {
    pub snapshot_count: usize,
    pub latest: Option<OpenRouterCreditsSnapshot>,
    pub has_grants: bool,
    pub total_credits: CurrencyTotals,
    pub total_usage: CurrencyTotals,
    pub grant_credits: CurrencyTotals,
    pub grant_usage: CurrencyTotals,
    pub remaining_credit: CurrencyTotals,
    pub lifetime_caveat: String,
}

/// Externally recorded purchase/fee section (cash flow, not inference spend).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PurchasesSection {
    pub purchase_count: usize,
    pub credit_amounts: CurrencyTotals,
    pub platform_fees: CurrencyTotals,
    pub total_charged: CurrencyTotals,
    pub currencies: Vec<String>,
}

/// Key-counter snapshot evidence section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeySection {
    pub latest: OpenRouterKeySnapshot,
}

/// Anti-double-count financial summary (all money per currency).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct FinancialSummary {
    /// PAYG credits consumed (inference expense).
    pub credits_consumed: CurrencyTotals,
    /// BYOK upstream actual cost when explicitly reported (separate expense).
    pub byok_actual: CurrencyTotals,
    /// Informational BYOK estimate (never added to spend).
    pub byok_estimated: CurrencyTotals,
    /// `credits_consumed + byok_actual` (per currency).
    pub total_inference_expense: CurrencyTotals,
    /// Same value as `total_inference_expense`; excludes purchases,
    /// estimates and remaining balance.
    pub total_spend: CurrencyTotals,
    /// Prepaid credit asset purchased (not inference expense).
    pub purchases_credit_amounts: CurrencyTotals,
    /// Purchase platform fees (separate cash/fee expense).
    pub purchases_platform_fees: CurrencyTotals,
    /// Cash paid for purchases incl. fees (`credit_amount + platform_fee`).
    pub purchases_total_charged: CurrencyTotals,
    /// Remaining credit balance snapshot (asset, not expense).
    pub remaining_credit_balance: CurrencyTotals,
}

/// Compatibility alias matching the schematic name.
pub type ReconciliationReport = OpenRouterReconciliationReport;

/// Full OpenRouter reconciliation report DTO (serialisable for API/CLI/UI).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct OpenRouterReconciliationReport {
    pub range: DateRange,
    pub generated_at: String,
    pub activity: ActivitySection,
    pub generations: GenerationSection,
    pub credits: CreditsSection,
    pub purchases: PurchasesSection,
    pub key_counters: Option<KeySection>,
    pub financials: FinancialSummary,
    /// Per-currency totals equal to `financials.total_spend` (convenience).
    pub currency_totals: CurrencyTotals,
    pub discrepancies: Vec<Discrepancy>,
    /// `true` only when there are no discrepancies, coverage is complete and
    /// all compared currency buckets are comparable.
    pub balanced: bool,
    pub coverage_complete: bool,
    /// `false` when multiple/unspecified currency buckets would be mixed.
    pub comparable_currencies: bool,
    pub tolerance_nanos: i64,
    pub warnings: Vec<String>,
}

/// Reconciliation service over combined `OpenRouterStore + UsageStore`.
pub struct OpenRouterReconciliation<'a, S: OpenRouterStore + UsageStore + ?Sized> {
    store: &'a S,
}

impl<'a, S: OpenRouterStore + UsageStore + ?Sized> OpenRouterReconciliation<'a, S> {
    pub fn new(store: &'a S) -> Self {
        Self { store }
    }

    /// Build the reconciliation report for `request` at time `now`.
    pub fn reconcile(
        &self,
        request: &ReconciliationRequest,
        now: &str,
    ) -> OpenRouterServiceResult<OpenRouterReconciliationReport> {
        if !is_valid_rfc3339_utc(now) {
            return Err(OpenRouterServiceError::Validation(
                "now must be an RFC3339 UTC timestamp".to_string(),
            ));
        }
        let tolerance = request
            .tolerance_nanos
            .unwrap_or(DEFAULT_RECONCILIATION_TOLERANCE_NANOS)
            .max(0);
        let (api_start, api_end) = completed_activity_window(now, OPENROUTER_ACTIVITY_WINDOW_DAYS)
            .map_err(OpenRouterServiceError::Validation)?;
        let from_date = request.range.from.as_deref().and_then(date_prefix);
        let to_date = request.range.to.as_deref().and_then(date_prefix);

        // ---- activity aggregates (never request rows) --------------------
        let aggregates =
            self.store
                .query_activity_aggregates(&crate::openrouter::OpenRouterAggregateQuery {
                    date_from: from_date.clone(),
                    date_to: to_date.clone(),
                    workspace_id: request.workspace_id.clone(),
                    limit: 10_000,
                    ..Default::default()
                })?;
        let mut activity = ActivitySection {
            is_aggregate_only: true,
            ..ActivitySection::default()
        };
        let mut activity_dates: BTreeSet<String> = BTreeSet::new();
        for row in &aggregates {
            activity.row_count += 1;
            activity_dates.insert(row.activity_date.clone());
            if let Some(usage) = row.usage_nanos {
                activity
                    .credits_used
                    .add_nanos(row.currency.as_deref(), usage);
            }
            if let Some(byok) = row.byok_usage_inference_nanos {
                activity
                    .byok_usage_inference
                    .add_nanos(row.currency.as_deref(), byok);
            }
            activity.requests = activity.requests.saturating_add(row.requests.unwrap_or(0));
            activity.prompt_tokens = activity
                .prompt_tokens
                .saturating_add(row.prompt_tokens.unwrap_or(0));
            activity.completion_tokens = activity
                .completion_tokens
                .saturating_add(row.completion_tokens.unwrap_or(0));
            activity.reasoning_tokens = activity
                .reasoning_tokens
                .saturating_add(row.reasoning_tokens.unwrap_or(0));
            activity.cached_tokens = activity
                .cached_tokens
                .saturating_add(row.cached_tokens.unwrap_or(0));
        }
        activity.dates = activity_dates.iter().cloned().collect();

        // ---- generation links + events -----------------------------------
        let all_links = self.store.list_generation_links(None, 10_000)?;
        let links: Vec<OpenRouterGenerationLink> = all_links
            .into_iter()
            .filter(|link| link_in_range(link, from_date.as_deref(), to_date.as_deref()))
            .collect();
        let linked_event_ids: BTreeSet<String> =
            links.iter().filter_map(|l| l.event_id.clone()).collect();
        let events = self.store.query_events(&UsageQuery {
            limit: 10_000,
            ..UsageQuery::default()
        })?;
        let range_events: Vec<UsageEvent> = events
            .into_iter()
            .filter(|event| event_in_range(event, from_date.as_deref(), to_date.as_deref()))
            .collect();
        let openrouter_events: Vec<UsageEvent> = range_events
            .iter()
            .filter(|event| is_openrouter_event(event) || linked_event_ids.contains(&event.id))
            .cloned()
            .collect();
        let mut event_dates: BTreeSet<String> = BTreeSet::new();
        let mut generations = GenerationSection::default();
        for event in &openrouter_events {
            generations.event_count += 1;
            generations.request_count = generations
                .request_count
                .saturating_add(u64::from(event.request_count));
            if let Some(day) = event_day(event) {
                event_dates.insert(day);
            }
            match event.billing_source {
                crate::event::BillingSource::PayAsYouGo => {
                    if let Some(actual) = event.actual_cost_nanos {
                        generations
                            .payg_actual
                            .add_nanos(event.currency.as_deref(), actual);
                    }
                    if let Some(est) = event.estimated_cost_nanos {
                        generations
                            .payg_estimated
                            .add_nanos(event.currency.as_deref(), est);
                    }
                }
                crate::event::BillingSource::Byok => {
                    if let Some(actual) = event.actual_cost_nanos {
                        generations
                            .byok_actual
                            .add_nanos(event.currency.as_deref(), actual);
                    }
                    if let Some(est) = event.estimated_cost_nanos {
                        generations
                            .byok_estimated
                            .add_nanos(event.currency.as_deref(), est);
                    }
                }
                _ => {}
            }
        }
        for link in &links {
            match link.lookup_status.as_str() {
                "linked" | "enriched" => generations.linked_links += 1,
                "pending" => generations.pending_links += 1,
                "missing" => generations.missing_links += 1,
                "error" => generations.error_links += 1,
                _ => {}
            }
            if let Some(v) = link.actual_cost_nanos {
                generations
                    .link_credits_charges
                    .add_nanos(link.currency.as_deref(), v);
            }
            if let Some(v) = link.upstream_inference_cost_nanos {
                generations
                    .link_upstream_actual
                    .add_nanos(link.currency.as_deref(), v);
            }
            if let Some(v) = link.estimated_upstream_cost_nanos {
                generations
                    .link_estimated_upstream
                    .add_nanos(link.currency.as_deref(), v);
            }
        }

        // ---- purchase records (cash flow / asset, never inference spend) --
        let all_purchases = self.store.list_purchases(None, None)?;
        let mut purchases = PurchasesSection::default();
        let mut purchase_currencies: BTreeSet<String> = BTreeSet::new();
        for purchase in all_purchases {
            let purchase_day = utc_day_from_timestamp(&purchase.purchased_at)
                .or_else(|| date_prefix(&purchase.purchased_at))
                .unwrap_or_default();
            if !date_in_optional_range(&purchase_day, from_date.as_deref(), to_date.as_deref()) {
                continue;
            }
            purchases.purchase_count += 1;
            let currency = normalize_currency_key(Some(&purchase.currency));
            purchase_currencies.insert(currency.clone());
            purchases
                .credit_amounts
                .add_nanos(Some(&purchase.currency), purchase.credit_amount_nanos);
            if let Some(fee) = purchase.platform_fee_nanos {
                purchases
                    .platform_fees
                    .add_nanos(Some(&purchase.currency), fee);
            }
            let effective_total = purchase.total_charged_nanos.or_else(|| {
                purchase
                    .platform_fee_nanos
                    .map(|fee| purchase.credit_amount_nanos.saturating_add(fee))
            });
            if let Some(total) = effective_total {
                purchases
                    .total_charged
                    .add_nanos(Some(&purchase.currency), total);
            }
        }
        purchases.currencies = purchase_currencies.into_iter().collect();

        // ---- credits snapshot (lifetime) ---------------------------------
        let latest = self.store.latest_credits_snapshot()?;
        let snapshot_count = self.store.list_credits_snapshots(1_000)?.len();
        let mut credits = CreditsSection {
            snapshot_count,
            latest: latest.clone(),
            lifetime_caveat: "GET /credits returns lifetime account totals (no period dimension); differences vs range consumption are classified PeriodMismatch".to_string(),
            ..CreditsSection::default()
        };
        if let Some(snap) = &latest {
            let currency_opt = snap.currency.as_deref();
            if let Some(v) = snap.total_credits_nanos {
                credits.total_credits.add_nanos(currency_opt, v);
            }
            if let Some(v) = snap.total_usage_nanos {
                credits.total_usage.add_nanos(currency_opt, v);
            }
            if let Some(v) = snap.grant_credits_nanos {
                credits.grant_credits.add_nanos(currency_opt, v);
            }
            if let Some(v) = snap.grant_usage_nanos {
                credits.grant_usage.add_nanos(currency_opt, v);
            }
            if let Some(v) = snap.remaining_credit_nanos {
                credits.remaining_credit.add_nanos(currency_opt, v);
            }
            credits.has_grants =
                snap.grant_credits_nanos.is_some() || snap.grant_usage_nanos.is_some();
        }

        // ---- key counter evidence ----------------------------------------
        let key_counters = self
            .store
            .latest_key_snapshot(None)?
            .map(|latest| KeySection { latest });

        // ---- coverage ----------------------------------------------------
        let requested_dates = compute_requested_dates(
            request,
            &api_start,
            &api_end,
            from_date.as_deref(),
            to_date.as_deref(),
        )?;
        let imported_dates: Vec<String> = match &request.activity_coverage {
            Some(cov) if !cov.imported_dates.is_empty() => {
                let mut set: BTreeSet<String> = cov.imported_dates.iter().cloned().collect();
                for d in &activity_dates {
                    set.insert(d.clone());
                }
                set.into_iter().collect()
            }
            _ => activity_dates.iter().cloned().collect(),
        };
        let out_of_window_dates: Vec<String> = {
            let mut set: BTreeSet<String> = requested_dates
                .iter()
                .filter(|d| d.as_str() < api_start.as_str() || d.as_str() > api_end.as_str())
                .cloned()
                .collect();
            if let Some(cov) = &request.activity_coverage {
                for d in &cov.out_of_window_dates {
                    set.insert(d.clone());
                }
            }
            set.into_iter().collect()
        };
        let failed_dates: Vec<String> = request
            .activity_coverage
            .as_ref()
            .map(|c| c.failed_dates.clone())
            .unwrap_or_default();
        let mut missing_set: BTreeSet<String> = failed_dates.iter().cloned().collect();
        if request.activity_coverage.is_none() {
            // Infer incomplete import when a generation event exists on a
            // requested in-window day with no imported activity row.
            for date in &requested_dates {
                let in_window =
                    date.as_str() >= api_start.as_str() && date.as_str() <= api_end.as_str();
                if in_window && !activity_dates.contains(date) && event_dates.contains(date) {
                    missing_set.insert(date.clone());
                }
            }
        } else if let Some(cov) = &request.activity_coverage {
            for date in &cov.requested_dates {
                let in_window =
                    date.as_str() >= api_start.as_str() && date.as_str() <= api_end.as_str();
                let imported = imported_dates.contains(date) || cov.imported_dates.contains(date);
                if in_window
                    && !imported
                    && !out_of_window_dates.contains(date)
                    && !missing_set.contains(date)
                {
                    missing_set.insert(date.clone());
                }
            }
        }
        let missing_dates: Vec<String> = missing_set.into_iter().collect();
        let activity_complete = out_of_window_dates.is_empty() && missing_dates.is_empty();
        activity.coverage = ActivityCoverage {
            api_window_start: api_start.clone(),
            api_window_end: api_end.clone(),
            requested_dates: requested_dates.clone(),
            imported_dates,
            missing_dates,
            failed_dates: failed_dates.clone(),
            out_of_window_dates,
            complete: activity_complete,
        };

        // ---- financial totals (anti-double-count) ------------------------
        let mut financials = FinancialSummary {
            credits_consumed: generations.payg_actual.clone(),
            byok_actual: generations.byok_actual.clone(),
            byok_estimated: generations.byok_estimated.clone(),
            ..FinancialSummary::default()
        };
        financials.total_inference_expense = financials.credits_consumed.clone();
        financials
            .total_inference_expense
            .merge(&financials.byok_actual);
        financials.total_spend = financials.total_inference_expense.clone();
        financials.purchases_credit_amounts = purchases.credit_amounts.clone();
        financials.purchases_platform_fees = purchases.platform_fees.clone();
        financials.purchases_total_charged = purchases.total_charged.clone();
        financials.remaining_credit_balance = credits.remaining_credit.clone();

        // ---- discrepancies + currency comparability ----------------------
        let mut discrepancies: Vec<Discrepancy> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let unresolved_links =
            generations.pending_links + generations.missing_links + generations.error_links;
        let historical_out_of_window = activity
            .coverage
            .out_of_window_dates
            .iter()
            .any(|d| d.as_str() < api_start.as_str());
        let future_out_of_window = activity
            .coverage
            .out_of_window_dates
            .iter()
            .any(|d| d.as_str() > api_end.as_str());
        let delayed_event = event_dates.iter().any(|d| d.as_str() > api_end.as_str());
        let coverage_complete = activity_complete && unresolved_links == 0;

        let activity_keys = nonzero_keys(&activity.credits_used);
        let generation_keys = nonzero_keys(&generations.payg_actual);
        let mut currency_mismatch_emitted = false;
        if !activity_keys.is_empty()
            && !generation_keys.is_empty()
            && activity_keys != generation_keys
        {
            let mut amount = first_currency_amount(&currency_diff(
                &activity.credits_used,
                &generations.payg_actual,
            ));
            if amount.nanos == 0 {
                let key = activity_keys
                    .iter()
                    .next()
                    .or_else(|| generation_keys.iter().next())
                    .cloned()
                    .unwrap_or_else(|| "unspecified".to_string());
                amount = CurrencyAmount::new(key, 0);
            }
            discrepancies.push(Discrepancy {
                kind: DiscrepancyKind::CurrencyMismatch,
                amount,
                tolerance_nanos: tolerance,
                evidence: format!(
                    "activity currencies [{}] vs generation currencies [{}] are not comparable; no FX conversion performed",
                    activity_keys.iter().cloned().collect::<Vec<_>>().join(", "),
                    generation_keys.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
                section: "activity_vs_generations".to_string(),
            });
            currency_mismatch_emitted = true;
        }

        // Activity credits (spent) vs generation PAYG actual.
        let diffs = currency_diff(&activity.credits_used, &generations.payg_actual);
        for diff in diffs {
            if diff.nanos == 0 {
                continue;
            }
            let abs = diff.nanos.abs();
            if abs <= tolerance {
                discrepancies.push(Discrepancy {
                    kind: DiscrepancyKind::Rounding,
                    amount: diff.clone(),
                    tolerance_nanos: tolerance,
                    evidence: format!(
                        "activity credits vs generation PAYG actual differ by {} nanos within rounding tolerance {} (evidence: activity rows={}, generation events={})",
                        abs, tolerance, activity.row_count, generations.event_count
                    ),
                    section: "activity_vs_generations".to_string(),
                });
                continue;
            }
            if currency_mismatch_emitted && activity_keys != generation_keys {
                continue;
            }
            let (kind, evidence) = if historical_out_of_window {
                (
                    DiscrepancyKind::MissingActivityWindow,
                    format!(
                        "requested dates outside /activity window {}..={} (missing history cannot be reconstructed from API)",
                        api_start, api_end
                    ),
                )
            } else if future_out_of_window || delayed_event {
                (
                    DiscrepancyKind::DelayedRecords,
                    format!(
                        "activity only covers completed UTC days up to {}; generation records for later dates (today/uncompleted day) are delayed",
                        api_end
                    ),
                )
            } else if !activity.coverage.missing_dates.is_empty()
                || !failed_dates.is_empty()
                || unresolved_links > 0
                || !activity_complete
            {
                (
                    DiscrepancyKind::IncompleteImport,
                    format!(
                        "coverage incomplete (missing dates: {}, failed dates: {}, unresolved links: {})",
                        activity.coverage.missing_dates.join(","),
                        failed_dates.join(","),
                        unresolved_links
                    ),
                )
            } else {
                (
                    DiscrepancyKind::Unknown,
                    format!(
                        "activity credits vs generation PAYG actual differ by {} nanos with no identified coverage cause (activity rows={}, generation events={})",
                        abs, activity.row_count, generations.event_count
                    ),
                )
            };
            discrepancies.push(Discrepancy {
                kind,
                amount: diff,
                tolerance_nanos: tolerance,
                evidence,
                section: "activity_vs_generations".to_string(),
            });
        }

        // BYOK: activity estimated/inference figure vs generation upstream actual.
        let byok_compare_actual = if totals_nonzero(&generations.byok_actual) {
            generations.byok_actual.clone()
        } else {
            generations.link_upstream_actual.clone()
        };
        for diff in currency_diff(&activity.byok_usage_inference, &byok_compare_actual) {
            if diff.nanos == 0 {
                continue;
            }
            let abs = diff.nanos.abs();
            if abs <= tolerance {
                discrepancies.push(Discrepancy {
                    kind: DiscrepancyKind::Rounding,
                    amount: diff,
                    tolerance_nanos: tolerance,
                    evidence: "activity BYOK usage vs generation upstream actual differ within rounding tolerance".to_string(),
                    section: "byok".to_string(),
                });
            } else if historical_out_of_window {
                discrepancies.push(Discrepancy {
                    kind: DiscrepancyKind::MissingActivityWindow,
                    amount: diff,
                    tolerance_nanos: tolerance,
                    evidence: "BYOK activity history outside /activity 30-day window".to_string(),
                    section: "byok".to_string(),
                });
            } else if future_out_of_window || delayed_event {
                discrepancies.push(Discrepancy {
                    kind: DiscrepancyKind::DelayedRecords,
                    amount: diff,
                    tolerance_nanos: tolerance,
                    evidence: "BYOK activity covers completed UTC days only; generation record is on an uncompleted day".to_string(),
                    section: "byok".to_string(),
                });
            } else if !activity_complete || unresolved_links > 0 {
                discrepancies.push(Discrepancy {
                    kind: DiscrepancyKind::IncompleteImport,
                    amount: diff,
                    tolerance_nanos: tolerance,
                    evidence: "BYOK coverage incomplete or links unresolved".to_string(),
                    section: "byok".to_string(),
                });
            } else {
                discrepancies.push(Discrepancy {
                    kind: DiscrepancyKind::Unknown,
                    amount: diff,
                    tolerance_nanos: tolerance,
                    evidence: "activity BYOK usage (estimated market rate) differs from generation upstream actual (provider-reported)".to_string(),
                    section: "byok".to_string(),
                });
            }
        }

        // Credits lifetime total vs range generation consumption -> PeriodMismatch.
        if let Some(snap) = &latest {
            let mut lifetime = CurrencyTotals::new();
            if let Some(usage) = snap.total_usage_nanos {
                lifetime.add_nanos(snap.currency.as_deref(), usage);
            }
            for diff in currency_diff(&lifetime, &generations.payg_actual) {
                if diff.nanos == 0 {
                    continue;
                }
                discrepancies.push(Discrepancy {
                    kind: DiscrepancyKind::PeriodMismatch,
                    amount: diff,
                    tolerance_nanos: tolerance,
                    evidence: format!(
                        "/credits total_usage is a lifetime account total (observed {}) while generation PAYG actual is limited to the requested range",
                        snap.observed_at
                    ),
                    section: "credits".to_string(),
                });
            }
        }

        // Scope mismatch: workspace/key-filtered activity/generations vs
        // account-wide /credits snapshot.
        if (request.workspace_id.is_some() || request.api_key_hash.is_some()) && latest.is_some() {
            let amount = first_currency_amount(&currency_diff(
                &credits.total_usage,
                &generations.payg_actual,
            ));
            discrepancies.push(Discrepancy {
                kind: DiscrepancyKind::ScopeMismatch,
                amount,
                tolerance_nanos: tolerance,
                evidence: format!(
                    "request scope filter (workspace={:?}, api_key_hash={:?}) limits activity/generations, but /credits snapshot is account-wide",
                    request.workspace_id, request.api_key_hash
                ),
                section: "credits".to_string(),
            });
        }

        // Missing generation links summary.
        if unresolved_links > 0 {
            let amount = first_currency_amount(&currency_diff(
                &activity.credits_used,
                &generations.payg_actual,
            ));
            discrepancies.push(Discrepancy {
                kind: DiscrepancyKind::MissingGenerationLink,
                amount,
                tolerance_nanos: tolerance,
                evidence: format!(
                    "generation links unresolved: pending={}, missing={}, error={}; costs may be incomplete",
                    generations.pending_links,
                    generations.missing_links,
                    generations.error_links
                ),
                section: "generations".to_string(),
            });
        }

        // Currency comparability across all reported monetary buckets.
        let all_keys = collect_currency_keys(&[
            &activity.credits_used,
            &activity.byok_usage_inference,
            &generations.payg_actual,
            &generations.byok_actual,
            &credits.total_usage,
            &purchases.total_charged,
        ]);
        let comparable_currencies = all_keys.len() <= 1 && !all_keys.contains("unspecified");
        if !comparable_currencies {
            warnings.push(format!(
                "incomparable/mixed currency buckets kept separate (no FX): {}",
                all_keys.iter().cloned().collect::<Vec<_>>().join(", ")
            ));
            if !currency_mismatch_emitted {
                let key = all_keys
                    .iter()
                    .next()
                    .cloned()
                    .unwrap_or_else(|| "unspecified".to_string());
                discrepancies.push(Discrepancy {
                    kind: DiscrepancyKind::CurrencyMismatch,
                    amount: CurrencyAmount::new(key, 0),
                    tolerance_nanos: tolerance,
                    evidence: format!(
                        "mixed or unspecified currency buckets present: {}; totals are kept per currency and are not comparable",
                        all_keys.iter().cloned().collect::<Vec<_>>().join(", ")
                    ),
                    section: "currency".to_string(),
                });
            }
        }
        if unresolved_links > 0 {
            warnings.push(format!(
                "{unresolved_links} generation link(s) have unresolved lookup status; report not balanced"
            ));
        }
        if !activity_complete {
            warnings.push(
                "activity coverage is incomplete (missing/out-of-window dates); report not balanced"
                    .to_string(),
            );
        }
        if !credits.lifetime_caveat.is_empty() && latest.is_some() {
            warnings.push(credits.lifetime_caveat.clone());
        }
        warnings.push(
            "credit purchases are prepaid cash flow / asset records and are excluded from total inference expense (anti-double-count)".to_string(),
        );

        let balanced = discrepancies.is_empty() && coverage_complete && comparable_currencies;
        let currency_totals = financials.total_spend.clone();
        Ok(OpenRouterReconciliationReport {
            range: request.range.clone(),
            generated_at: now.to_string(),
            activity,
            generations,
            credits,
            purchases,
            key_counters,
            financials,
            currency_totals,
            discrepancies,
            balanced,
            coverage_complete,
            comparable_currencies,
            tolerance_nanos: tolerance,
            warnings,
        })
    }

    /// Integration with the existing Go-vs-OpenRouter comparison: each event
    /// is read once by `billing_source`; OpenRouter PAYG actual + Go fixed
    /// charges form combined spend; estimates and credit purchases are excluded.
    pub fn compare_go_vs_openrouter(
        &self,
        range: &DateRange,
        now: &str,
    ) -> OpenRouterServiceResult<ComparisonReport> {
        if !is_valid_rfc3339_utc(now) {
            return Err(OpenRouterServiceError::Validation(
                "now must be a valid RFC3339 UTC timestamp".to_string(),
            ));
        }
        let from_date = range.from.as_deref().and_then(date_prefix);
        let to_date = range.to.as_deref().and_then(date_prefix);
        let events: Vec<UsageEvent> = self
            .store
            .query_events(&UsageQuery {
                limit: 10_000,
                ..UsageQuery::default()
            })?
            .into_iter()
            .filter(|event| event_in_range(event, from_date.as_deref(), to_date.as_deref()))
            .collect();
        let charges: Vec<FixedCharge> = self
            .store
            .list_fixed_charges(None, 10_000)?
            .into_iter()
            .filter(|charge| {
                fixed_charge_in_range(charge, from_date.as_deref(), to_date.as_deref())
            })
            .collect();
        Ok(compare_go_vs_openrouter(&events, &charges))
    }
}

fn is_openrouter_event(event: &UsageEvent) -> bool {
    let matches = |value: Option<&str>| {
        value
            .map(|v| v.trim().eq_ignore_ascii_case(OPENROUTER_PROVIDER_ID))
            .unwrap_or(false)
    };
    matches(event.provider_id.as_deref())
        || matches(event.model_provider.as_deref())
        || matches(event.billing_provider.as_deref())
        || event
            .source
            .eq_ignore_ascii_case(crate::openrouter::backfill::OPENROUTER_API_SOURCE)
        || event
            .adapter_id
            .eq_ignore_ascii_case(crate::openrouter::backfill::OPENROUTER_ADAPTER_ID)
}

fn event_day(event: &UsageEvent) -> Option<String> {
    utc_day_from_timestamp(&event.occurred_at).or_else(|| date_prefix(&event.occurred_at))
}

fn event_in_range(event: &UsageEvent, from: Option<&str>, to: Option<&str>) -> bool {
    match event_day(event) {
        Some(day) => date_in_optional_range(&day, from, to),
        None => from.is_none() && to.is_none(),
    }
}

fn link_in_range(link: &OpenRouterGenerationLink, from: Option<&str>, to: Option<&str>) -> bool {
    if from.is_none() && to.is_none() {
        return true;
    }
    let created = link
        .raw_generation_json
        .as_ref()
        .and_then(|raw| raw.get("created_at"))
        .and_then(|v| v.as_str())
        .and_then(|s| utc_day_from_timestamp(s).or_else(|| date_prefix(s)))
        .or_else(|| {
            utc_day_from_timestamp(&link.first_seen_at).or_else(|| date_prefix(&link.first_seen_at))
        })
        .or_else(|| {
            utc_day_from_timestamp(&link.last_synced_at)
                .or_else(|| date_prefix(&link.last_synced_at))
        });
    match created {
        Some(day) => date_in_optional_range(&day, from, to),
        None => true,
    }
}

fn fixed_charge_in_range(charge: &FixedCharge, from: Option<&str>, to: Option<&str>) -> bool {
    if from.is_none() && to.is_none() {
        return true;
    }
    let start = charge
        .period_start
        .as_deref()
        .and_then(|s| utc_day_from_timestamp(s).or_else(|| date_prefix(s)));
    let end = charge
        .period_end
        .as_deref()
        .and_then(|s| utc_day_from_timestamp(s).or_else(|| date_prefix(s)));
    let (Some(start), Some(end)) = (start, end) else {
        return true;
    };
    let start_ok = to.map(|to| start.as_str() <= to).unwrap_or(true);
    let end_ok = from.map(|from| end.as_str() >= from).unwrap_or(true);
    start_ok && end_ok
}

fn compute_requested_dates(
    request: &ReconciliationRequest,
    api_start: &str,
    _api_end: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> OpenRouterServiceResult<Vec<String>> {
    if let Some(cov) = &request.activity_coverage {
        if !cov.requested_dates.is_empty() {
            let mut set: BTreeSet<String> = cov.requested_dates.iter().cloned().collect();
            for d in &cov.out_of_window_dates {
                set.insert(d.clone());
            }
            return Ok(set.into_iter().collect());
        }
    }
    match (from, to) {
        (Some(from), Some(to)) => {
            expand_date_range(from, to).map_err(OpenRouterServiceError::Validation)
        }
        (Some(from), None) => {
            let end = if from <= api_start { api_start } else { from };
            if is_valid_date(from) && end >= from {
                expand_date_range(from, end).map_err(OpenRouterServiceError::Validation)
            } else {
                Ok(vec![from.to_string()])
            }
        }
        (None, Some(to)) => {
            let start = if api_start <= to { api_start } else { to };
            if is_valid_date(to) && start <= to {
                expand_date_range(start, to).map_err(OpenRouterServiceError::Validation)
            } else {
                Ok(vec![to.to_string()])
            }
        }
        (None, None) => Ok(Vec::new()),
    }
}

fn nonzero_keys(totals: &CurrencyTotals) -> BTreeSet<String> {
    totals
        .by_currency
        .iter()
        .filter(|(_, amount)| amount.nanos != 0)
        .map(|(key, _)| key.clone())
        .collect()
}

fn totals_nonzero(totals: &CurrencyTotals) -> bool {
    totals.by_currency.values().any(|a| a.nanos != 0)
}

fn collect_currency_keys(totals: &[&CurrencyTotals]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for item in totals {
        for (key, amount) in &item.by_currency {
            if amount.nanos != 0 {
                keys.insert(key.clone());
            }
        }
    }
    keys
}

/// Per-currency `left - right`, including currencies present on only one side.
fn currency_diff(left: &CurrencyTotals, right: &CurrencyTotals) -> Vec<CurrencyAmount> {
    let mut keys: BTreeSet<String> = BTreeSet::new();
    keys.extend(left.by_currency.keys().cloned());
    keys.extend(right.by_currency.keys().cloned());
    let mut out = Vec::new();
    for key in keys {
        let l = left.by_currency.get(&key).map(|a| a.nanos).unwrap_or(0);
        let r = right.by_currency.get(&key).map(|a| a.nanos).unwrap_or(0);
        if l != r {
            out.push(CurrencyAmount::new(key, l.saturating_sub(r)));
        }
    }
    out
}

fn first_currency_amount(items: &[CurrencyAmount]) -> CurrencyAmount {
    items
        .first()
        .cloned()
        .unwrap_or_else(|| CurrencyAmount::new("unspecified", 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{
        BillingSource, ChargeKind, Completeness, CostConfidence, CostProvenance, IntegrationEvent,
    };
    use crate::openrouter::test_support::FakeStore;
    use crate::openrouter::{
        OpenRouterActivityAggregate, OpenRouterCreditPurchase, OpenRouterCreditsSnapshot,
        OpenRouterGenerationLink, OpenRouterStore,
    };
    use crate::store::UsageStore;

    const NOW: &str = "2026-12-20T12:00:00Z";

    fn event(
        id: &str,
        day: &str,
        billing: BillingSource,
        actual: Option<i64>,
        currency: Option<&str>,
    ) -> UsageEvent {
        UsageEvent {
            id: id.into(),
            idempotency_key: Some(format!("test:{id}")),
            occurred_at: format!("{day}T12:00:00Z"),
            source: "gateway".into(),
            adapter_id: "gateway".into(),
            provider_id: Some("openrouter".into()),
            model_id: Some("example/model-beta".into()),
            actual_cost_nanos: actual,
            currency: currency.map(str::to_string),
            billing_source: billing,
            cost_provenance: CostProvenance::ProviderBillingApi,
            cost_confidence: CostConfidence::High,
            completeness: Completeness::Complete,
            request_count: 1,
            ..UsageEvent::default()
        }
    }

    fn seed_event(store: &FakeStore, ev: UsageEvent) {
        store
            .ingest(vec![IntegrationEvent::from_usage(
                ev.adapter_id.clone(),
                "v1",
                ev,
            )])
            .unwrap();
    }

    fn seed_activity(
        store: &FakeStore,
        date: &str,
        usage_nanos: i64,
        byok_nanos: Option<i64>,
        currency: Option<&str>,
    ) {
        store
            .upsert_activity_aggregates(vec![OpenRouterActivityAggregate {
                activity_date: date.into(),
                model: "example/model-beta".into(),
                provider_name: Some("Example Provider Alpha".into()),
                requests: Some(1),
                usage_nanos: Some(usage_nanos),
                byok_usage_inference_nanos: byok_nanos,
                currency: currency.map(str::to_string),
                ..OpenRouterActivityAggregate::default()
            }])
            .unwrap();
    }

    fn seed_credits(store: &FakeStore, total_credits: Option<i64>, total_usage: Option<i64>) {
        store
            .insert_credits_snapshot(OpenRouterCreditsSnapshot {
                observed_at: "2026-12-20T10:00:00Z".into(),
                total_credits_nanos: total_credits,
                total_usage_nanos: total_usage,
                currency: Some("USD".into()),
                ..OpenRouterCreditsSnapshot::default()
            })
            .unwrap();
    }

    #[test]
    fn t_or_07_credits_purchases_reconciliation_anti_double_count() {
        let store = FakeStore::new();
        let svc = OpenRouterReconciliation::new(&store);
        seed_event(
            &store,
            event(
                "ev-1",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(650_400),
                Some("USD"),
            ),
        );
        seed_event(
            &store,
            event(
                "ev-2",
                "2026-12-19",
                BillingSource::Byok,
                Some(12_300_000),
                Some("USD"),
            ),
        );
        seed_activity(&store, "2026-12-19", 650_400, None, Some("USD"));
        seed_credits(&store, Some(100_000_000_000), Some(42_500_000_000));
        store
            .insert_purchase(OpenRouterCreditPurchase {
                purchased_at: "2026-12-19T09:00:00Z".into(),
                credit_amount_nanos: 5_000_000_000,
                platform_fee_nanos: Some(100_000_000),
                total_charged_nanos: Some(5_100_000_000),
                currency: "USD".into(),
                external_id: Some("pay-1".into()),
                ..OpenRouterCreditPurchase::default()
            })
            .unwrap();

        let report = svc
            .reconcile(
                &ReconciliationRequest::for_range(Some("2026-12-19"), Some("2026-12-19")),
                NOW,
            )
            .unwrap();
        assert_eq!(report.activity.requests, 1);
        assert!(report.activity.is_aggregate_only);
        assert_eq!(
            report.financials.credits_consumed.get("USD").unwrap().nanos,
            650_400
        );
        assert_eq!(
            report.financials.byok_actual.get("USD").unwrap().nanos,
            12_300_000
        );
        // total spend = credits consumed + BYOK actual; purchases excluded.
        assert_eq!(
            report.financials.total_spend.get("USD").unwrap().nanos,
            650_400 + 12_300_000
        );
        assert_eq!(
            report.currency_totals.get("USD").unwrap().nanos,
            650_400 + 12_300_000
        );
        assert_eq!(
            report
                .financials
                .purchases_total_charged
                .get("USD")
                .unwrap()
                .nanos,
            5_100_000_000
        );
        assert_eq!(
            report
                .financials
                .purchases_platform_fees
                .get("USD")
                .unwrap()
                .nanos,
            100_000_000
        );
        assert_eq!(
            report
                .financials
                .purchases_credit_amounts
                .get("USD")
                .unwrap()
                .nanos,
            5_000_000_000
        );
        assert_eq!(
            report
                .financials
                .remaining_credit_balance
                .get("USD")
                .unwrap()
                .nanos,
            57_500_000_000
        );
        // Purchase amount not in total spend (anti-double-count).
        assert!(!report
            .financials
            .total_spend
            .get("USD")
            .unwrap()
            .nanos
            .eq(&5_100_000_000));
        // Lifetime credits vs range -> PeriodMismatch, so not balanced.
        assert!(report
            .discrepancies
            .iter()
            .any(|d| d.kind == DiscrepancyKind::PeriodMismatch));
        assert!(!report.balanced);
    }

    #[test]
    fn t_or_09_discrepancy_classes() {
        // Rounding (within tolerance).
        let store = FakeStore::new();
        seed_event(
            &store,
            event(
                "ev-r",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(650_400),
                Some("USD"),
            ),
        );
        seed_activity(&store, "2026-12-19", 650_400 + 500_000, None, Some("USD"));
        let report = OpenRouterReconciliation::new(&store)
            .reconcile(
                &ReconciliationRequest::for_range(Some("2026-12-19"), Some("2026-12-19")),
                NOW,
            )
            .unwrap();
        assert!(report
            .discrepancies
            .iter()
            .any(|d| d.kind == DiscrepancyKind::Rounding));
        assert!(!report.balanced);

        // IncompleteImport: generation event on Dec18 without activity row.
        let store = FakeStore::new();
        seed_event(
            &store,
            event(
                "ev-i",
                "2026-12-18",
                BillingSource::PayAsYouGo,
                Some(5_000_000),
                Some("USD"),
            ),
        );
        seed_event(
            &store,
            event(
                "ev-i2",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(5_000_000),
                Some("USD"),
            ),
        );
        seed_activity(&store, "2026-12-19", 5_000_000, None, Some("USD"));
        let report = OpenRouterReconciliation::new(&store)
            .reconcile(
                &ReconciliationRequest::for_range(Some("2026-12-18"), Some("2026-12-19")),
                NOW,
            )
            .unwrap();
        assert!(report
            .discrepancies
            .iter()
            .any(|d| d.kind == DiscrepancyKind::IncompleteImport));
        assert!(!report.coverage_complete);

        // DelayedRecords: event on today (uncompleted UTC day) outside activity.
        let store = FakeStore::new();
        seed_event(
            &store,
            event(
                "ev-d",
                "2026-12-20",
                BillingSource::PayAsYouGo,
                Some(2_000_000),
                Some("USD"),
            ),
        );
        seed_activity(&store, "2026-12-19", 0, None, Some("USD"));
        let report = OpenRouterReconciliation::new(&store)
            .reconcile(
                &ReconciliationRequest::for_range(Some("2026-12-19"), Some("2026-12-20")),
                NOW,
            )
            .unwrap();
        assert!(report
            .discrepancies
            .iter()
            .any(|d| d.kind == DiscrepancyKind::DelayedRecords));

        // PeriodMismatch from lifetime credits snapshot.
        let store = FakeStore::new();
        seed_event(
            &store,
            event(
                "ev-p",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(1_000_000),
                Some("USD"),
            ),
        );
        seed_activity(&store, "2026-12-19", 1_000_000, None, Some("USD"));
        seed_credits(&store, Some(100_000_000_000), Some(9_000_000_000));
        let report = OpenRouterReconciliation::new(&store)
            .reconcile(
                &ReconciliationRequest::for_range(Some("2026-12-19"), Some("2026-12-19")),
                NOW,
            )
            .unwrap();
        assert!(report
            .discrepancies
            .iter()
            .any(|d| d.kind == DiscrepancyKind::PeriodMismatch));

        // ScopeMismatch with workspace filter + account credits.
        let store = FakeStore::new();
        seed_event(
            &store,
            event(
                "ev-s",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(1_000_000),
                Some("USD"),
            ),
        );
        seed_activity(&store, "2026-12-19", 1_000_000, None, Some("USD"));
        seed_credits(&store, Some(100_000_000_000), Some(1_000_000));
        let mut req = ReconciliationRequest::for_range(Some("2026-12-19"), Some("2026-12-19"));
        req.workspace_id = Some("ws-1".into());
        let report = OpenRouterReconciliation::new(&store)
            .reconcile(&req, NOW)
            .unwrap();
        assert!(report
            .discrepancies
            .iter()
            .any(|d| d.kind == DiscrepancyKind::ScopeMismatch));

        // Missing generation link: pending link in range.
        let store = FakeStore::new();
        seed_event(
            &store,
            event(
                "ev-m",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(1_000_000),
                Some("USD"),
            ),
        );
        seed_activity(&store, "2026-12-19", 1_000_000, None, Some("USD"));
        store
            .upsert_generation_link(OpenRouterGenerationLink {
                generation_id: "gen-pending".into(),
                lookup_status: "pending".into(),
                first_seen_at: "2026-12-19T12:00:00Z".into(),
                last_synced_at: "2026-12-19T12:00:00Z".into(),
                ..OpenRouterGenerationLink::default()
            })
            .unwrap();
        let report = OpenRouterReconciliation::new(&store)
            .reconcile(
                &ReconciliationRequest::for_range(Some("2026-12-19"), Some("2026-12-19")),
                NOW,
            )
            .unwrap();
        assert!(report
            .discrepancies
            .iter()
            .any(|d| d.kind == DiscrepancyKind::MissingGenerationLink));
        assert!(!report.balanced);

        // Unknown: large difference with full coverage and no other cause.
        let store = FakeStore::new();
        seed_event(
            &store,
            event(
                "ev-u",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(5_000_000),
                Some("USD"),
            ),
        );
        seed_activity(&store, "2026-12-19", 1_000_000, None, Some("USD"));
        let report = OpenRouterReconciliation::new(&store)
            .reconcile(
                &ReconciliationRequest::for_range(Some("2026-12-19"), Some("2026-12-19")),
                NOW,
            )
            .unwrap();
        assert!(report
            .discrepancies
            .iter()
            .any(|d| d.kind == DiscrepancyKind::Unknown));
    }

    #[test]
    fn t_or_16_currency_separation_and_incomparable_mixed_buckets() {
        let store = FakeStore::new();
        seed_event(
            &store,
            event(
                "ev-usd",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(1_000_000),
                Some("USD"),
            ),
        );
        seed_event(
            &store,
            event(
                "ev-eur",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(2_000_000),
                Some("EUR"),
            ),
        );
        seed_event(
            &store,
            event(
                "ev-null",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(3_000_000),
                None,
            ),
        );
        seed_activity(&store, "2026-12-19", 6_000_000, None, Some("USD"));
        let report = OpenRouterReconciliation::new(&store)
            .reconcile(
                &ReconciliationRequest::for_range(Some("2026-12-19"), Some("2026-12-19")),
                NOW,
            )
            .unwrap();
        assert_eq!(
            report.financials.credits_consumed.get("USD").unwrap().nanos,
            1_000_000
        );
        assert_eq!(
            report.financials.credits_consumed.get("EUR").unwrap().nanos,
            2_000_000
        );
        assert_eq!(
            report
                .financials
                .credits_consumed
                .get("unspecified")
                .unwrap()
                .nanos,
            3_000_000
        );
        assert!(!report.comparable_currencies);
        assert!(report
            .discrepancies
            .iter()
            .any(|d| d.kind == DiscrepancyKind::CurrencyMismatch));
        assert!(report.warnings.iter().any(|w| w.contains("incomparable")));
    }

    #[test]
    fn t_or_17_go_vs_openrouter_no_double_count_with_purchase() {
        let store = FakeStore::new();
        seed_event(
            &store,
            event(
                "ev-payg",
                "2026-12-19",
                BillingSource::PayAsYouGo,
                Some(10_000_000),
                Some("USD"),
            ),
        );
        seed_event(
            &store,
            event(
                "ev-go",
                "2026-12-19",
                BillingSource::SubscriptionAllowance,
                None,
                Some("USD"),
            ),
        );
        store
            .insert_fixed_charge(FixedCharge {
                provider_id: "opencode-go".into(),
                period_start: Some("2026-12-01T00:00:00Z".into()),
                period_end: Some("2027-01-01T00:00:00Z".into()),
                amount_nanos: 25_000_000,
                currency: "USD".into(),
                charge_kind: ChargeKind::SubscriptionFixed,
                source: Some("manual".into()),
                recorded_at: "2026-12-19T00:00:00Z".into(),
                notes: None,
                raw_source_json: None,
                id: String::new(),
                idempotency_key: None,
            })
            .unwrap();
        // Purchase record must not leak into either comparison side.
        store
            .insert_purchase(OpenRouterCreditPurchase {
                purchased_at: "2026-12-19T09:00:00Z".into(),
                credit_amount_nanos: 5_000_000_000,
                platform_fee_nanos: Some(100_000_000),
                total_charged_nanos: Some(5_100_000_000),
                currency: "USD".into(),
                external_id: Some("pay-compare".into()),
                ..OpenRouterCreditPurchase::default()
            })
            .unwrap();
        let svc = OpenRouterReconciliation::new(&store);
        let comparison = svc
            .compare_go_vs_openrouter(
                &DateRange {
                    from: Some("2026-12-19".into()),
                    to: Some("2026-12-19".into()),
                },
                NOW,
            )
            .unwrap();
        assert_eq!(comparison.openrouter.event_count, 1);
        assert_eq!(comparison.opencode_go.event_count, 1);
        assert_eq!(
            comparison.openrouter.actual_spend.get("USD").unwrap().nanos,
            10_000_000
        );
        assert_eq!(
            comparison
                .opencode_go
                .fixed_charges
                .get("USD")
                .unwrap()
                .nanos,
            25_000_000
        );
        assert_eq!(comparison.total_spend.get("USD").unwrap().nanos, 35_000_000);
        assert!(comparison.comparable);
    }
}
