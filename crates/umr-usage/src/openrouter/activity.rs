//! OpenRouter `/activity` historical import / incremental sync (OR-4.2/4.3).
//!
//! The official `GET /activity` endpoint only exposes the last 30 completed
//! UTC days as daily × model × endpoint × provider (× workspace) aggregate
//! rows, with no `limit`/`offset` pagination. This importer:
//!
//! * iterates explicit dates (manual range / last-N completed days / full
//!   window) within the rolling 30-day window;
//! * reports an explicit [`ActivityImportStatus::OutsideApiWindow`] status and
//!   coverage gaps when any requested date falls outside that window — never a
//!   silent empty success and never fabricated history;
//! * upserts `openrouter_activity_aggregates` rows with deterministic keys
//!   (`is_aggregate = true` invariant), updating delayed rows in place and
//!   deduplicating re-imports;
//! * **never** creates `usage_events` rows — the importer only depends on
//!   [`OpenRouterStore`], not `UsageStore`;
//! * honours an explicit `record_usage_history` setting by writing nothing and
//!   returning [`ActivityImportStatus::Disabled`].

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::billing::openrouter::{
    OpenRouterActivityParams, OpenRouterActivityRow, OpenRouterClient, OpenRouterCredential,
};
use crate::openrouter::util::{
    completed_activity_window, date_to_day, expand_date_range, is_valid_date, nanos_from_major,
    utc_day_from_timestamp, OPENROUTER_ACTIVITY_WINDOW_DAYS,
};
use crate::openrouter::{
    OpenRouterActivityAggregate, OpenRouterServiceError, OpenRouterServiceResult, OpenRouterStore,
};

/// Default number of trailing completed UTC days re-fetched incrementally to
/// absorb delayed/late provider records.
pub const DEFAULT_INCREMENTAL_DAYS: usize = 3;

/// Outcome status of an activity import run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ActivityImportStatus {
    /// Every requested date was inside the API window and fetched.
    #[default]
    Ok,
    /// At least one requested date lies outside the rolling 30-completed-UTC-
    /// day `/activity` window (nothing was fabricated for those dates).
    OutsideApiWindow,
    /// `record_usage_history` is disabled; nothing was fetched or written.
    Disabled,
}

/// Options/context for one import run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivityImportOptions {
    /// Master usage-history recording switch; `false` skips all writes/fetches.
    pub record_usage_history: bool,
    /// Optional provider-side `api_key_hash` filter.
    pub api_key_hash: Option<String>,
    /// Optional provider-side `user_id` filter (org members).
    pub user_id: Option<String>,
    /// Send `group_by=workspace` (splits aggregate rows by workspace).
    pub group_by_workspace: bool,
    /// Optional provider-side `workspace_id` filter.
    pub workspace_id: Option<String>,
}

impl Default for ActivityImportOptions {
    fn default() -> Self {
        Self {
            record_usage_history: true,
            api_key_hash: None,
            user_id: None,
            group_by_workspace: false,
            workspace_id: None,
        }
    }
}

/// Typed report returned by every activity import entry point.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivityImportReport {
    /// Overall status (`ok`, `outside_api_window`, `disabled`).
    pub status: ActivityImportStatus,
    /// Requested range start (`YYYY-MM-DD`), when derivable.
    pub requested_from: Option<String>,
    /// Requested range end (`YYYY-MM-DD`), when derivable.
    pub requested_to: Option<String>,
    /// Current rolling API window start (oldest available completed UTC day).
    pub api_window_start: String,
    /// Current rolling API window end (most recent completed UTC day = yesterday).
    pub api_window_end: String,
    /// All dates requested in this run (sorted, deduplicated).
    pub requested_dates: Vec<String>,
    /// In-window dates successfully fetched (including zero-row days).
    pub dates: Vec<String>,
    /// Dates that fall outside the rolling API window (coverage gap).
    pub outside_window_dates: Vec<String>,
    /// Human-readable coverage gaps (outside-window dates, etc.).
    pub coverage_gaps: Vec<String>,
    /// Aggregates newly inserted.
    pub imported: usize,
    /// Existing aggregates updated in place (delayed/late records).
    pub updated: usize,
    /// Existing identical aggregates skipped (dedupe).
    pub duplicates: usize,
    /// Rows rejected (missing model/date or explicit non-aggregate marker).
    pub rejected: usize,
    /// Total aggregate rows submitted in this run.
    pub total_rows: usize,
    /// Safe operational warnings (never contain secrets/prompts).
    pub warnings: Vec<String>,
}

impl Default for ActivityImportReport {
    fn default() -> Self {
        Self {
            status: ActivityImportStatus::Ok,
            requested_from: None,
            requested_to: None,
            api_window_start: String::new(),
            api_window_end: String::new(),
            requested_dates: Vec::new(),
            dates: Vec::new(),
            outside_window_dates: Vec::new(),
            coverage_gaps: Vec::new(),
            imported: 0,
            updated: 0,
            duplicates: 0,
            rejected: 0,
            total_rows: 0,
            warnings: Vec::new(),
        }
    }
}

/// Compatibility alias matching the schematic name.
pub type ImportReport = ActivityImportReport;

/// `/activity` historical/incremental importer over a mockable client + store.
pub struct OpenRouterActivityImporter<'a, S: OpenRouterStore + ?Sized> {
    client: &'a OpenRouterClient,
    store: &'a S,
}

impl<'a, S: OpenRouterStore + ?Sized> OpenRouterActivityImporter<'a, S> {
    pub fn new(client: &'a OpenRouterClient, store: &'a S) -> Self {
        Self { client, store }
    }

    /// Sync an explicit list of UTC dates (`YYYY-MM-DD`).
    pub fn sync_dates(
        &self,
        credential: &OpenRouterCredential,
        dates: &[String],
        options: &ActivityImportOptions,
        now: &str,
    ) -> OpenRouterServiceResult<ActivityImportReport> {
        if dates.is_empty() {
            return Err(OpenRouterServiceError::Validation(
                "at least one activity date is required".to_string(),
            ));
        }
        for date in dates {
            if !is_valid_date(date) {
                return Err(OpenRouterServiceError::Validation(format!(
                    "activity date must be a valid YYYY-MM-DD UTC date, got {date:?}"
                )));
            }
        }
        let requested: BTreeSet<String> = dates.iter().cloned().collect();
        let requested_dates: Vec<String> = requested.into_iter().collect();
        let from = requested_dates.first().cloned();
        let to = requested_dates.last().cloned();
        self.process_dates(credential, requested_dates, from, to, options, now)
    }

    /// Incremental sync of the trailing `days` completed UTC days (default 3).
    /// Values above 30 report the older dates as `outside_api_window`.
    pub fn sync_last_completed_days(
        &self,
        credential: &OpenRouterCredential,
        days: usize,
        options: &ActivityImportOptions,
        now: &str,
    ) -> OpenRouterServiceResult<ActivityImportReport> {
        if days == 0 {
            return Err(OpenRouterServiceError::Validation(
                "last completed days must be >= 1".to_string(),
            ));
        }
        let today = utc_day_from_timestamp(now).ok_or_else(|| {
            OpenRouterServiceError::Validation("now must be an RFC3339 UTC timestamp".into())
        })?;
        let today_day = date_to_day(&today)
            .ok_or_else(|| OpenRouterServiceError::Validation("invalid current UTC day".into()))?;
        let end_day = today_day - 1;
        let start_day = end_day - (days as i64 - 1);
        let from = super::util::day_to_date(start_day);
        let to = super::util::day_to_date(end_day);
        let dates = expand_date_range(&from, &to).map_err(OpenRouterServiceError::Validation)?;
        self.process_dates(credential, dates, Some(from), Some(to), options, now)
    }

    /// Alias for an opt-in scheduler tick re-fetching the trailing `last_days`
    /// completed UTC days while honouring `record_usage_history`.
    pub fn sync_incremental(
        &self,
        credential: &OpenRouterCredential,
        last_days: usize,
        options: &ActivityImportOptions,
        now: &str,
    ) -> OpenRouterServiceResult<ActivityImportReport> {
        self.sync_last_completed_days(credential, last_days, options, now)
    }

    /// Sync an inclusive date range (`YYYY-MM-DD`). Dates outside the rolling
    /// 30-completed-UTC-day API window yield `outside_api_window` status and
    /// coverage gaps (in-window dates are still imported).
    pub fn sync_range(
        &self,
        credential: &OpenRouterCredential,
        from: &str,
        to: &str,
        options: &ActivityImportOptions,
        now: &str,
    ) -> OpenRouterServiceResult<ActivityImportReport> {
        let dates = expand_date_range(from, to).map_err(OpenRouterServiceError::Validation)?;
        self.process_dates(
            credential,
            dates,
            Some(from.trim().to_string()),
            Some(to.trim().to_string()),
            options,
            now,
        )
    }

    /// Backfill the entire rolling 30-completed-UTC-day window.
    pub fn sync_window(
        &self,
        credential: &OpenRouterCredential,
        options: &ActivityImportOptions,
        now: &str,
    ) -> OpenRouterServiceResult<ActivityImportReport> {
        let (from, to) = completed_activity_window(now, OPENROUTER_ACTIVITY_WINDOW_DAYS)
            .map_err(OpenRouterServiceError::Validation)?;
        self.sync_range(credential, &from, &to, options, now)
    }

    fn process_dates(
        &self,
        credential: &OpenRouterCredential,
        requested_dates: Vec<String>,
        requested_from: Option<String>,
        requested_to: Option<String>,
        options: &ActivityImportOptions,
        now: &str,
    ) -> OpenRouterServiceResult<ActivityImportReport> {
        let (api_start, api_end) = completed_activity_window(now, OPENROUTER_ACTIVITY_WINDOW_DAYS)
            .map_err(OpenRouterServiceError::Validation)?;
        let mut report = ActivityImportReport {
            requested_from,
            requested_to,
            api_window_start: api_start.clone(),
            api_window_end: api_end.clone(),
            requested_dates: requested_dates.clone(),
            ..ActivityImportReport::default()
        };
        if !options.record_usage_history {
            report.status = ActivityImportStatus::Disabled;
            report.warnings.push(
                "record_usage_history is disabled; activity import skipped without writing data"
                    .to_string(),
            );
            return Ok(report);
        }

        for date in requested_dates {
            if date < api_start || date > api_end {
                report.outside_window_dates.push(date.clone());
                report.coverage_gaps.push(format!(
                    "{date}: outside OpenRouter /activity window {api_start}..={api_end} (last 30 completed UTC days); no rows fabricated"
                ));
                continue;
            }
            let params = OpenRouterActivityParams {
                date: Some(date.clone()),
                api_key_hash: options.api_key_hash.clone(),
                user_id: options.user_id.clone(),
                group_by_workspace: options.group_by_workspace,
                workspace_id: options.workspace_id.clone(),
            };
            let rows = self
                .client
                .get_activity(credential, &params)
                .map_err(OpenRouterServiceError::from_api)?;
            report.dates.push(date.clone());

            let mut aggregates = Vec::with_capacity(rows.len());
            for row in rows {
                if let Some(aggregate) = map_activity_row(&row, &date, now, &mut report) {
                    aggregates.push(aggregate);
                }
            }
            if aggregates.is_empty() {
                continue;
            }
            report.total_rows += aggregates.len();
            let stored = self
                .store
                .upsert_activity_aggregates(aggregates)
                .map_err(OpenRouterServiceError::from)?;
            report.imported += stored.inserted;
            report.updated += stored.updated;
            report.duplicates += stored.duplicates;
            report.rejected += stored.rejected;
        }

        if !report.outside_window_dates.is_empty() {
            report.status = ActivityImportStatus::OutsideApiWindow;
        } else {
            report.status = ActivityImportStatus::Ok;
        }
        Ok(report)
    }
}

/// Map one provider `/activity` aggregate row to a store aggregate. Returns
/// `None` (and records a warning/rejection) when the row cannot be represented
/// honestly without fabricating required keys.
fn map_activity_row(
    row: &OpenRouterActivityRow,
    requested_date: &str,
    now: &str,
    report: &mut ActivityImportReport,
) -> Option<OpenRouterActivityAggregate> {
    if !row.row_is_aggregate() {
        report.rejected += 1;
        report.warnings.push(format!(
            "activity row for {requested_date} had isAggregate=false; rejected (aggregates only)"
        ));
        return None;
    }
    let model = row
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let activity_date = row
        .date
        .as_deref()
        .map(str::trim)
        .filter(|d| is_valid_date(d))
        .unwrap_or(requested_date)
        .to_string();
    let usage_nanos = nanos_from_major(row.usage);
    let byok_nanos = nanos_from_major(row.byok_usage_inference);
    let currency = if usage_nanos.is_some() || byok_nanos.is_some() {
        Some("USD".to_string())
    } else {
        None
    };
    let raw_source_json = serde_json::to_value(row).ok();
    Some(OpenRouterActivityAggregate {
        id: String::new(),
        idempotency_key: None,
        activity_date,
        model: model.to_string(),
        model_permaslug: row.model_permaslug.clone(),
        endpoint_id: row.endpoint_id.clone(),
        provider_name: row.provider_name.clone(),
        workspace_id: row.workspace_id.clone(),
        requests: row.requests,
        prompt_tokens: row.prompt_tokens,
        completion_tokens: row.completion_tokens,
        reasoning_tokens: row.reasoning_tokens,
        cached_tokens: row.cached_tokens,
        usage_nanos,
        byok_usage_inference_nanos: byok_nanos,
        currency,
        is_aggregate: true,
        source: "openrouter_activity".to_string(),
        imported_at: now.to_string(),
        raw_source_json,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openrouter::test_support::{test_credential, FakeStore, MockHttp};
    use crate::openrouter::OpenRouterStore;
    use crate::store::{UsageQuery, UsageStore};

    const FIX_ACTIVITY: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_activity_multi.json");

    fn client(http: &std::sync::Arc<MockHttp>) -> OpenRouterClient {
        OpenRouterClient::new(http.clone())
    }

    #[test]
    fn t_or_04_activity_incremental_import_dedupes_and_updates_delayed_rows() {
        let (_backend, credential) = test_credential("sk-or-v1-activity-test");
        let http = std::sync::Arc::new(MockHttp::new());
        http.add_persistent("/activity", 200, FIX_ACTIVITY);
        let store = FakeStore::new();
        let client = client(&http);
        let importer = OpenRouterActivityImporter::new(&client, &store);
        let options = ActivityImportOptions::default();
        let now = "2026-12-20T12:00:00Z";

        let first = importer
            .sync_range(&credential, "2026-12-18", "2026-12-19", &options, now)
            .unwrap();
        assert_eq!(first.status, ActivityImportStatus::Ok);
        assert_eq!(first.imported, 4);
        assert_eq!(first.updated, 0);
        assert_eq!(first.duplicates, 4); // second requested date refetches all fixture rows
        assert_eq!(first.dates, vec!["2026-12-18", "2026-12-19"]);
        assert_eq!(store.aggregates().len(), 4);

        // Incremental re-sync: identical rows dedupe, no growth.
        let second = importer
            .sync_last_completed_days(&credential, 3, &options, now)
            .unwrap();
        assert_eq!(second.status, ActivityImportStatus::Ok);
        assert_eq!(second.imported, 0);
        assert!(second.duplicates >= 4);
        assert_eq!(store.aggregates().len(), 4);

        // Delayed date row updates in place (usage changed).
        http.add_persistent("/activity", 200, &FIX_ACTIVITY.replace("0.0123", "0.0999"));
        let third = importer
            .sync_dates(&credential, &["2026-12-18".to_string()], &options, now)
            .unwrap();
        assert_eq!(third.status, ActivityImportStatus::Ok);
        assert_eq!(third.updated, 1);
        assert_eq!(store.aggregates().len(), 4);
    }

    #[test]
    fn t_or_05_out_of_window_is_explicit_and_never_empty_success() {
        let (_backend, credential) = test_credential("sk-or-v1-activity-test");
        let http = std::sync::Arc::new(MockHttp::new());
        let store = FakeStore::new();
        let client = client(&http);
        let importer = OpenRouterActivityImporter::new(&client, &store);
        let report = importer
            .sync_range(
                &credential,
                "2026-11-01",
                "2026-11-02",
                &ActivityImportOptions::default(),
                "2026-12-20T12:00:00Z",
            )
            .unwrap();
        assert_eq!(report.status, ActivityImportStatus::OutsideApiWindow);
        assert_eq!(report.imported, 0);
        assert_eq!(
            report.outside_window_dates,
            vec!["2026-11-01", "2026-11-02"]
        );
        assert_eq!(report.coverage_gaps.len(), 2);
        assert_eq!(report.api_window_start, "2026-11-20");
        assert_eq!(report.api_window_end, "2026-12-19");
        assert!(http.requests().is_empty());
    }

    #[test]
    fn t_or_06_aggregates_never_create_usage_events_and_respect_switch() {
        let (_backend, credential) = test_credential("sk-or-v1-activity-test");
        let http = std::sync::Arc::new(MockHttp::new());
        http.add_persistent("/activity", 200, FIX_ACTIVITY);
        let store = FakeStore::new();
        let client = client(&http);
        let importer = OpenRouterActivityImporter::new(&client, &store);

        let disabled = importer
            .sync_window(
                &credential,
                &ActivityImportOptions {
                    record_usage_history: false,
                    ..ActivityImportOptions::default()
                },
                "2026-12-20T12:00:00Z",
            )
            .unwrap();
        assert_eq!(disabled.status, ActivityImportStatus::Disabled);
        assert!(http.requests().is_empty());
        assert!(store.aggregates().is_empty());

        let report = importer
            .sync_window(
                &credential,
                &ActivityImportOptions::default(),
                "2026-12-20T12:00:00Z",
            )
            .unwrap();
        assert_eq!(report.status, ActivityImportStatus::Ok);
        assert!(!store.aggregates().is_empty());
        assert!(store
            .aggregates()
            .iter()
            .all(|a| a.is_aggregate && a.idempotency_key.is_some()));
        assert!(store
            .query_events(&UsageQuery::default())
            .unwrap()
            .is_empty());
        assert_eq!(store.events().len(), 0);

        // Store query honours range/workspace filters.
        let rows = store
            .query_activity_aggregates(&crate::openrouter::OpenRouterAggregateQuery {
                date_from: Some("2026-12-18".into()),
                date_to: Some("2026-12-18".into()),
                workspace_id: Some("ws-synth-or-0001".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 2);
        let requests: u64 = rows.iter().filter_map(|r| r.requests).sum();
        assert_eq!(requests, 6);
    }
}
