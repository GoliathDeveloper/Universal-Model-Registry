//! `umr usage …` subcommands (usage telemetry Inc-6.2/6.3 + Inc-5/7 adapter
//! ingest wiring).
//!
//! Synchronous, read-only report/allowance/comparison/integration commands plus
//! a confirmation-gated `prune` and `ingest`. All commands open the shared
//! operational SQLite usage ledger (`$UMR_OPERATIONS_DB`, else
//! `~/.local/share/umr/operations.sqlite`) and honour `--json` schema 1 via
//! [`super::emit_json`].

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Subcommand;
use serde_json::{json, Value};

use umr_core::error::{Error, Result as UmrResult};
use umr_core::registry::Registry;
use umr_core::secret::{parse_secret_ref, SecretStore};
use umr_secrets::{InMemorySecretStore, SecretStoreBackend};
use umr_storage::SqliteUsageStore;
use umr_usage::adapter::{
    AdapterDetection, AgentUsageAdapter, DetectionStatus, ImportBatch, ImportContext,
};
use umr_usage::analytics::{
    aggregate_events_with_context, compare_go_vs_openrouter_with_snapshots, summarize,
    summarize_fixed_charges, AggregationReport, ComparisonReport, DateRange, Dimension,
    InferredMetrics, OutcomeSummary, Period, UsageFacts, UsageSummary,
};
use umr_usage::billing::openrouter::{
    OpenRouterApiError, OpenRouterClient, OpenRouterCredential, OpenRouterEndpoint,
    OpenRouterKeyKind,
};
use umr_usage::billing::{BillingHttp, ReqwestBillingHttp};
use umr_usage::compat::default_compatibility_registry;
use umr_usage::cost::major_units_to_nanos;
use umr_usage::event::{
    is_valid_currency, is_valid_rfc3339_utc, now_rfc3339_utc, parse_rfc3339_utc_epoch_secs,
    AllowanceSnapshot, FixedCharge, OutcomeRecord, UsageEvent,
};
use umr_usage::health::AdapterHealth;
use umr_usage::ingest::MAX_INGEST_BATCH;
use umr_usage::money::{normalize_currency_key, CurrencyTotals, UNSPECIFIED_CURRENCY};
use umr_usage::openrouter::activity::{
    ActivityImportOptions, ActivityImportReport, OpenRouterActivityImporter,
    DEFAULT_INCREMENTAL_DAYS,
};
use umr_usage::openrouter::backfill::{BackfillReport, OpenRouterGenerationBackfill};
use umr_usage::openrouter::connection::{
    OpenRouterConnectRequest, OpenRouterConnectionService, OpenRouterConnectionStatusReport,
};
use umr_usage::openrouter::credits::{
    CreditsSnapshotReport, KeySnapshotReport, OpenRouterCreditsService, OpenRouterPurchaseService,
};
use umr_usage::openrouter::reconciliation::{
    OpenRouterReconciliation, OpenRouterReconciliationReport, ReconciliationRequest,
};
use umr_usage::openrouter::{
    OpenRouterConnection, OpenRouterCreditPurchase, OpenRouterServiceError, OpenRouterStore,
};
use umr_usage::retention::{PruneReport, RetentionPolicy};
use umr_usage::store::{UsageQuery, UsageStore};

use super::{emit_json, load_or_new, prompt_confirm, resolve_operations_db_path};

/// Usage telemetry subcommands (`umr usage report|allowances|compare|integrations|summary|prune`).
#[derive(Debug, Subcommand)]
pub enum UsageCommand {
    /// Aggregate usage events into a dimension/period report (facts + inferred).
    Report {
        /// Grouping dimension: overall, provider, model, agent, project,
        /// subagent, session or task.
        #[arg(long, default_value = "overall")]
        dimension: String,
        /// UTC period bucket: daily, weekly or monthly.
        #[arg(long, default_value = "daily")]
        period: String,
        /// Inclusive start date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        from: Option<String>,
        /// Inclusive end date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        to: Option<String>,
        /// Filter to one ISO-4217 currency (currencies are never mixed).
        #[arg(long)]
        currency: Option<String>,
        /// Opt-in FX conversion: also report totals converted into this ISO-4217
        /// currency using the FX rate table (never applied to stored totals).
        #[arg(long)]
        convert: Option<String>,
        /// Path to the FX rate table JSON (defaults to ~/.config/umr/fx-rates.json
        /// or $UMR_FX_RATES).
        #[arg(long = "fx-rates")]
        fx_rates: Option<PathBuf>,
    },
    /// Show the latest allowance snapshot per provider/window and fixed charges.
    Allowances {},
    /// Compare OpenCode Go allowance/subscription economics against OpenRouter PAYG.
    Compare {
        /// Period label recorded alongside the comparison: daily, weekly or monthly.
        #[arg(long, default_value = "daily")]
        period: String,
        /// Inclusive start date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        from: Option<String>,
        /// Inclusive end date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        to: Option<String>,
        /// Filter to one ISO-4217 currency (currencies are never mixed).
        #[arg(long)]
        currency: Option<String>,
    },
    /// List agent compatibility/integration records.
    Integrations {},
    /// List registered usage adapters and their compatibility records.
    Adapters {},
    /// Import usage events from local agent session logs or hook spools.
    Ingest {
        /// Adapter id to import, or `all` for every registered adapter.
        #[arg(long, default_value = "all")]
        adapter: String,
        /// Explicit file or directory to import instead of scanning the home.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Home directory to scan (defaults to $HOME / %USERPROFILE%).
        #[arg(long)]
        home: Option<PathBuf>,
        /// Only import events at or after this date (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        since: Option<String>,
        /// Maximum number of events kept per adapter.
        #[arg(long)]
        limit: Option<usize>,
        /// Parse and report without writing to the usage ledger.
        #[arg(long = "dry-run")]
        dry_run: bool,
        /// Approve the import non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
    /// Show overall measured facts and explicitly labelled inferred metrics.
    Summary {
        /// Inclusive start date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        from: Option<String>,
        /// Inclusive end date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        to: Option<String>,
        /// Filter to one ISO-4217 currency (currencies are never mixed).
        #[arg(long)]
        currency: Option<String>,
        /// Opt-in FX conversion: also report totals converted into this ISO-4217
        /// currency using the FX rate table (never applied to stored totals).
        #[arg(long)]
        convert: Option<String>,
        /// Path to the FX rate table JSON (defaults to ~/.config/umr/fx-rates.json
        /// or $UMR_FX_RATES).
        #[arg(long = "fx-rates")]
        fx_rates: Option<PathBuf>,
    },
    /// Prune usage events and allowance snapshots older than configured retention.
    Prune {
        /// Approve the deletion non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
    /// OpenRouter integration (connection, activity sync, credits, purchases, reconcile).
    Openrouter {
        /// OpenRouter subcommand (status, connect, rotate, revoke, sync-activity, ...).
        #[command(subcommand)]
        cmd: OpenRouterCommand,
    },
    /// OpenCode Go provider allowance polling.
    OpencodeGo {
        #[command(subcommand)]
        cmd: OpencodeGoCommand,
    },
}

/// OpenCode Go provider subcommands (`umr usage opencode-go …`).
#[derive(Debug, Clone, Subcommand)]
pub enum OpencodeGoCommand {
    /// Poll the OpenCode Go usage endpoint once and store snapshots + health.
    Poll {
        /// Approve the snapshot/health write non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
}

/// OpenRouter provider subcommands (`umr usage openrouter …`).
#[derive(Debug, Clone, Subcommand)]
pub enum OpenRouterCommand {
    /// Show stored OpenRouter connection status (read-only unless --validate).
    Status {
        /// Validate the stored credential via GET /key and update auth health.
        #[arg(long)]
        validate: bool,
    },
    /// Store an OpenRouter connection (SecretRef only; raw API keys are rejected).
    Connect {
        /// SecretRef `store:key`, e.g. `environment:OPENROUTER_API_KEY` or `keychain:umr/openrouter`.
        #[arg(long)]
        credential_ref: String,
        /// Credential kind: inference, management or auto (default: inference).
        #[arg(long, default_value = "auto")]
        kind: String,
        /// Optional non-secret connection label.
        #[arg(long)]
        label: Option<String>,
        /// Skip the best-effort GET /key auth validation after storing.
        #[arg(long = "no-validate")]
        no_validate: bool,
        /// Approve the connection write non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
    /// Rotate the stored connection to a new SecretRef and re-validate auth.
    Rotate {
        /// New SecretRef `store:key` (raw API keys are rejected).
        #[arg(long)]
        credential_ref: String,
        /// Credential kind: inference, management or auto (default: keep/auto).
        #[arg(long, default_value = "auto")]
        kind: String,
        /// Approve the rotation non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
    /// Revoke the stored connection locally (no OpenRouter-side key deletion).
    Revoke {
        /// Approve the revocation non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
    /// Import /activity daily aggregates (last-N days or an explicit date range).
    SyncActivity {
        /// Number of trailing completed UTC days to sync (default 3).
        #[arg(long)]
        days: Option<usize>,
        /// Inclusive start date (YYYY-MM-DD).
        #[arg(long)]
        from: Option<String>,
        /// Inclusive end date (YYYY-MM-DD).
        #[arg(long)]
        to: Option<String>,
        /// Approve the import non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
    /// Look up one generation id read-only, or apply/enrich it into the ledger.
    #[command(alias = "lookup-generation")]
    Generation {
        /// OpenRouter generation id (`gen-...`).
        generation_id: String,
        /// Apply/enrich the generation into the ledger and generation links (write).
        #[arg(long = "apply", visible_alias = "enrich")]
        apply: bool,
        /// Approve the ledger write non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
    /// List stored credits snapshots, or sync `/credits` + `/key` with --sync.
    Credits {
        /// Fetch `/credits` and `/key` and store balance snapshots (write).
        #[arg(long)]
        sync: bool,
        /// Optional key hash recorded on the `/key` snapshot when syncing.
        #[arg(long)]
        key_hash: Option<String>,
        /// Approve the sync write non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
    /// List or record manual credit purchases and platform fees.
    #[command(alias = "purchase")]
    Purchases {
        #[command(subcommand)]
        cmd: Option<PurchasesCommand>,
    },
    /// Compute the OpenRouter reconciliation report (per-currency, anti-double-count).
    Reconcile {
        /// Inclusive start date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        from: Option<String>,
        /// Inclusive end date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        to: Option<String>,
        /// Filter discrepancies to one ISO-4217 currency.
        #[arg(long)]
        currency: Option<String>,
        /// Optional period label: daily, weekly, monthly or all.
        #[arg(long)]
        period: Option<String>,
    },
}

/// `umr usage openrouter purchases …` subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum PurchasesCommand {
    /// List recorded OpenRouter credit purchases and fees.
    List {
        /// Inclusive start date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        from: Option<String>,
        /// Inclusive end date/bound (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        to: Option<String>,
    },
    /// Record one manual credit purchase (or fee-bearing purchase) in a currency.
    Add {
        /// Purchase date (YYYY-MM-DD or RFC3339 UTC).
        #[arg(long)]
        date: String,
        /// Credit amount in major units (must be > 0).
        #[arg(long)]
        amount: f64,
        /// ISO-4217 currency code (e.g. USD).
        #[arg(long)]
        currency: String,
        /// Optional platform fee in major units (must be >= 0).
        #[arg(long)]
        fee: Option<f64>,
        /// Record source: manual, csv or mpp_purchase.
        #[arg(long, default_value = "manual")]
        kind: String,
        /// Optional free-form note (never a secret or prompt).
        #[arg(long)]
        note: Option<String>,
        /// Approve the purchase write non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
}

/// Execute one `umr usage …` subcommand; returns the process exit code.
pub fn run_usage(
    cmd: UsageCommand,
    registry_path: &Path,
    json: bool,
    usage_db: Option<&Path>,
) -> UmrResult<i32> {
    let store = open_store(usage_db)?;
    match cmd {
        UsageCommand::Report {
            dimension,
            period,
            from,
            to,
            currency,
            convert,
            fx_rates,
        } => cmd_report(
            &store,
            ReportCli {
                dimension: &dimension,
                period: &period,
                from: from.as_deref(),
                to: to.as_deref(),
                currency: currency.as_deref(),
                convert: convert.as_deref(),
                fx_rates: fx_rates.as_deref(),
                json,
            },
        ),
        UsageCommand::Allowances {} => cmd_allowances(&store, json),
        UsageCommand::Compare {
            period,
            from,
            to,
            currency,
        } => cmd_compare(
            &store,
            &period,
            from.as_deref(),
            to.as_deref(),
            currency.as_deref(),
            json,
        ),
        UsageCommand::Integrations {} => cmd_integrations(&store, json),
        UsageCommand::Adapters {} => cmd_adapters(&store, json),
        UsageCommand::Ingest {
            adapter,
            path,
            home,
            since,
            limit,
            dry_run,
            yes,
        } => cmd_ingest(
            &store,
            registry_path,
            IngestRequest {
                adapter,
                path,
                home,
                since,
                limit,
                dry_run,
            },
            yes,
            json,
        ),
        UsageCommand::Summary {
            from,
            to,
            currency,
            convert,
            fx_rates,
        } => cmd_summary(
            &store,
            from.as_deref(),
            to.as_deref(),
            currency.as_deref(),
            convert.as_deref(),
            fx_rates.as_deref(),
            json,
        ),
        UsageCommand::Prune { yes } => cmd_prune(&store, registry_path, yes, json),
        UsageCommand::Openrouter { cmd } => cmd_openrouter(&store, registry_path, cmd, json),
        UsageCommand::OpencodeGo { cmd } => cmd_opencode_go(&store, registry_path, cmd, json),
    }
}

fn open_store(usage_db: Option<&Path>) -> UmrResult<SqliteUsageStore> {
    let path = match usage_db {
        Some(path) => path.to_path_buf(),
        None => {
            let home = std::env::var("HOME")
                .ok()
                .filter(|h| !h.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            resolve_operations_db_path(&home)
        }
    };
    SqliteUsageStore::open(&path).map_err(|e| {
        Error::operational(format!(
            "failed to open usage database {}: {e}",
            path.display()
        ))
    })
}

fn map_store_err(err: impl std::fmt::Display) -> Error {
    Error::operational(format!("usage store error: {err}"))
}

fn parse_dimension(raw: &str) -> UmrResult<Dimension> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "overall" => Ok(Dimension::Overall),
        "provider" => Ok(Dimension::Provider),
        "model" => Ok(Dimension::Model),
        "agent" => Ok(Dimension::Agent),
        "project" => Ok(Dimension::Project),
        "subagent" | "agent_subagent" | "agent-subagent" => Ok(Dimension::AgentSubagent),
        "session" => Ok(Dimension::Session),
        "task" => Ok(Dimension::Task),
        other => Err(Error::validation(format!(
            "unknown dimension '{other}'; expected overall, provider, model, agent, project, subagent, session or task"
        ))),
    }
}

fn parse_period(raw: &str) -> UmrResult<Period> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "daily" | "day" => Ok(Period::Daily),
        "weekly" | "week" => Ok(Period::Weekly),
        "monthly" | "month" => Ok(Period::Monthly),
        other => Err(Error::validation(format!(
            "unknown period '{other}'; expected daily, weekly or monthly"
        ))),
    }
}

fn normalize_timestamp(field: &str, value: &str, end_of_day: bool) -> UmrResult<String> {
    let trimmed = value.trim();
    if trimmed.len() == 10 && trimmed.as_bytes()[4] == b'-' && trimmed.as_bytes()[7] == b'-' {
        let candidate = if end_of_day {
            format!("{trimmed}T23:59:59Z")
        } else {
            format!("{trimmed}T00:00:00Z")
        };
        if is_valid_rfc3339_utc(&candidate) {
            return Ok(candidate);
        }
    }
    if is_valid_rfc3339_utc(trimmed) {
        return Ok(trimmed.to_string());
    }
    Err(Error::validation(format!(
        "{field} must be YYYY-MM-DD or an RFC3339 UTC timestamp, got {value:?}"
    )))
}

fn build_range(from: Option<&str>, to: Option<&str>) -> UmrResult<DateRange> {
    let from = from
        .map(|v| normalize_timestamp("--from", v, false))
        .transpose()?;
    let to = to
        .map(|v| normalize_timestamp("--to", v, true))
        .transpose()?;
    if let (Some(f), Some(t)) = (&from, &to) {
        if let (Some(fe), Some(te)) = (
            parse_rfc3339_utc_epoch_secs(f),
            parse_rfc3339_utc_epoch_secs(t),
        ) {
            if fe > te {
                return Err(Error::validation("--from must not be after --to"));
            }
        }
    }
    Ok(DateRange { from, to })
}

fn parse_currency_filter(currency: Option<&str>) -> UmrResult<Option<String>> {
    let Some(raw) = currency else {
        return Ok(None);
    };
    let normalized = normalize_currency_key(Some(raw));
    if normalized != UNSPECIFIED_CURRENCY && !is_valid_currency(&normalized) {
        return Err(Error::validation(format!(
            "--currency must be a 3-letter ISO-4217 code, got {raw:?}"
        )));
    }
    Ok(Some(normalized))
}

fn timestamp_in_range(ts: &str, range: &DateRange) -> bool {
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

fn fixed_charge_in_range(charge: &FixedCharge, range: &DateRange) -> bool {
    if range.from.is_none() && range.to.is_none() {
        return true;
    }
    match (&charge.period_start, &charge.period_end) {
        (Some(start), Some(_)) => timestamp_in_range(start, range),
        _ => timestamp_in_range(&charge.recorded_at, range),
    }
}

fn currency_matches(value: Option<&str>, filter: Option<&str>) -> bool {
    match filter {
        None => true,
        Some(expected) => normalize_currency_key(value) == normalize_currency_key(Some(expected)),
    }
}

struct LedgerInputs {
    events: Vec<UsageEvent>,
    outcomes: Vec<OutcomeRecord>,
    fixed_charges: Vec<FixedCharge>,
    snapshots: Vec<AllowanceSnapshot>,
}

fn load_inputs(
    store: &dyn UsageStore,
    range: &DateRange,
    currency: Option<&str>,
) -> UmrResult<LedgerInputs> {
    let query = UsageQuery {
        from: range.from.clone(),
        to: range.to.clone(),
        limit: 1_000_000,
        ..UsageQuery::default()
    };
    let events = store
        .query_events(&query)
        .map_err(map_store_err)?
        .into_iter()
        .filter(|e| {
            timestamp_in_range(&e.occurred_at, range)
                && currency_matches(e.currency.as_deref(), currency)
        })
        .collect();
    let outcomes = store
        .list_outcomes(1_000_000)
        .map_err(map_store_err)?
        .into_iter()
        .filter(|o| timestamp_in_range(&o.observed_at, range))
        .collect();
    let fixed_charges = store
        .list_fixed_charges(None, 1_000_000)
        .map_err(map_store_err)?
        .into_iter()
        .filter(|c| {
            fixed_charge_in_range(c, range) && currency_matches(Some(&c.currency), currency)
        })
        .collect();
    let snapshots = store
        .list_allowance_snapshots(None, None, 10_000)
        .map_err(map_store_err)?;
    Ok(LedgerInputs {
        events,
        outcomes,
        fixed_charges,
        snapshots,
    })
}

fn build_report(
    store: &dyn UsageStore,
    dimension: Dimension,
    period: Period,
    range: &DateRange,
    currency: Option<&str>,
) -> UmrResult<AggregationReport> {
    let inputs = load_inputs(store, range, currency)?;
    Ok(aggregate_events_with_context(
        &inputs.events,
        &inputs.outcomes,
        &inputs.fixed_charges,
        &inputs.snapshots,
        dimension,
        period,
    ))
}

fn build_summary(
    store: &dyn UsageStore,
    range: &DateRange,
    currency: Option<&str>,
) -> UmrResult<UsageSummary> {
    let inputs = load_inputs(store, range, currency)?;
    Ok(summarize(
        &inputs.events,
        &inputs.outcomes,
        &inputs.fixed_charges,
        &inputs.snapshots,
    ))
}

fn build_compare(
    store: &dyn UsageStore,
    range: &DateRange,
    currency: Option<&str>,
) -> UmrResult<ComparisonReport> {
    let inputs = load_inputs(store, range, currency)?;
    Ok(compare_go_vs_openrouter_with_snapshots(
        &inputs.events,
        &inputs.fixed_charges,
        &inputs.snapshots,
    ))
}

fn latest_snapshots(store: &dyn UsageStore) -> UmrResult<Vec<AllowanceSnapshot>> {
    let all = store
        .list_allowance_snapshots(None, None, 10_000)
        .map_err(map_store_err)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut latest = Vec::new();
    for snap in all {
        if seen.insert((snap.provider_id.clone(), snap.window)) {
            latest.push(snap);
        }
    }
    Ok(latest)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

struct ReportCli<'a> {
    dimension: &'a str,
    period: &'a str,
    from: Option<&'a str>,
    to: Option<&'a str>,
    currency: Option<&'a str>,
    convert: Option<&'a str>,
    fx_rates: Option<&'a Path>,
    json: bool,
}

fn cmd_report(store: &dyn UsageStore, opts: ReportCli<'_>) -> UmrResult<i32> {
    let ReportCli {
        dimension,
        period,
        from,
        to,
        currency,
        convert,
        fx_rates,
        json,
    } = opts;
    let dim = parse_dimension(dimension)?;
    let per = parse_period(period)?;
    let range = build_range(from, to)?;
    let cur = parse_currency_filter(currency)?;
    let report = build_report(store, dim, per, &range, cur.as_deref())?;
    let fx = fx_conversion_block(convert, fx_rates, &report.totals.currency_totals)?;
    if json {
        let mut data = serde_json::to_value(&report)
            .map_err(|e| Error::operational(format!("failed to serialize report: {e}")))?;
        if let Some(conversion) = &fx {
            let value = serde_json::to_value(conversion).map_err(|e| {
                Error::operational(format!("failed to serialize FX conversion: {e}"))
            })?;
            if let Some(obj) = data.as_object_mut() {
                obj.insert("fx".into(), value);
            }
        }
        emit_json("usage report", data)?;
    } else {
        println!("{}", render_report_human(&report, &range, cur.as_deref()));
        if let Some(conversion) = &fx {
            println!("{}", render_fx_human(conversion));
        }
    }
    Ok(0)
}

fn cmd_summary(
    store: &dyn UsageStore,
    from: Option<&str>,
    to: Option<&str>,
    currency: Option<&str>,
    convert: Option<&str>,
    fx_rates: Option<&Path>,
    json: bool,
) -> UmrResult<i32> {
    let range = build_range(from, to)?;
    let cur = parse_currency_filter(currency)?;
    let summary = build_summary(store, &range, cur.as_deref())?;
    let fx = fx_conversion_block(convert, fx_rates, &summary.currency_totals)?;
    if json {
        let mut data = serde_json::to_value(&summary)
            .map_err(|e| Error::operational(format!("failed to serialize summary: {e}")))?;
        if let Some(conversion) = &fx {
            let value = serde_json::to_value(conversion).map_err(|e| {
                Error::operational(format!("failed to serialize FX conversion: {e}"))
            })?;
            if let Some(obj) = data.as_object_mut() {
                obj.insert("fx".into(), value);
            }
        }
        emit_json("usage summary", data)?;
    } else {
        println!("{}", render_summary_human(&summary, &range, cur.as_deref()));
        if let Some(conversion) = &fx {
            println!("{}", render_fx_human(conversion));
        }
    }
    Ok(0)
}

/// Opt-in FX conversion for CLI totals: loads the rate table (explicit path or
/// default) and converts `totals` into `convert` when requested.
fn fx_conversion_block(
    convert: Option<&str>,
    fx_rates: Option<&Path>,
    totals: &CurrencyTotals,
) -> UmrResult<Option<umr_usage::fx::CurrencyConversion>> {
    let Some(target) = convert else {
        return Ok(None);
    };
    let table = match fx_rates {
        Some(path) => umr_usage::fx::FxTable::load_from(path),
        None => umr_usage::fx::FxTable::load_default(),
    }
    .map_err(|e| {
        Error::operational(format!(
            "FX conversion requested but the rate table is unavailable: {e}"
        ))
    })?;
    let conversion = table
        .convert_totals(totals, target)
        .map_err(|e| Error::operational(format!("FX conversion into '{target}' failed: {e}")))?;
    Ok(Some(conversion))
}

fn render_fx_human(conversion: &umr_usage::fx::CurrencyConversion) -> String {
    let mut out = format!(
        "FX (opt-in, table base {}, as_of {}{}): {} {}{}",
        conversion.base,
        conversion.as_of.as_deref().unwrap_or("unknown"),
        conversion
            .source
            .as_deref()
            .map(|s| format!(", source {s}"))
            .unwrap_or_default(),
        format_amount_nanos(conversion.total.nanos),
        conversion.target,
        if conversion.unconverted.is_empty() {
            String::new()
        } else {
            format!(
                " (unconverted: {})",
                conversion
                    .unconverted
                    .iter()
                    .map(|a| format!("{} {}", format_amount_nanos(a.nanos), a.currency))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    );
    out.push('\n');
    out
}

fn cmd_allowances(store: &dyn UsageStore, json: bool) -> UmrResult<i32> {
    let latest = latest_snapshots(store)?;
    let fixed = store
        .list_fixed_charges(None, 1000)
        .map_err(map_store_err)?;
    let fixed_totals = summarize_fixed_charges(&fixed);
    if json {
        let snaps = serde_json::to_value(&latest)
            .map_err(|e| Error::operational(format!("failed to serialize allowances: {e}")))?;
        let charges = serde_json::to_value(&fixed)
            .map_err(|e| Error::operational(format!("failed to serialize fixed charges: {e}")))?;
        let totals = serde_json::to_value(&fixed_totals)
            .map_err(|e| Error::operational(format!("failed to serialize totals: {e}")))?;
        emit_json(
            "usage allowances",
            json!({
                "allowances": snaps,
                "count": latest.len(),
                "fixed_charges": charges,
                "fixed_charge_totals": totals,
            }),
        )?;
    } else {
        println!("{}", render_allowances_human(&latest, &fixed));
    }
    Ok(0)
}

fn cmd_compare(
    store: &dyn UsageStore,
    period: &str,
    from: Option<&str>,
    to: Option<&str>,
    currency: Option<&str>,
    json: bool,
) -> UmrResult<i32> {
    let per = parse_period(period)?;
    let range = build_range(from, to)?;
    let cur = parse_currency_filter(currency)?;
    let report = build_compare(store, &range, cur.as_deref())?;
    if json {
        let mut data = comparison_value(&report)?;
        if let Some(obj) = data.as_object_mut() {
            obj.insert("period".into(), json!(period_name(per)));
        }
        emit_json("usage compare", data)?;
    } else {
        println!(
            "{}",
            render_compare_human(&report, per, &range, cur.as_deref())
        );
    }
    Ok(0)
}

fn collect_integrations(
    store: &dyn UsageStore,
) -> UmrResult<Vec<umr_usage::compat::CompatibilityRecord>> {
    let mut registry = default_compatibility_registry();
    // Full compatibility registry (8 adapters + 16 ecosystem rows) overrides the
    // base research rows unless a stored `adapter_compatibility` record overrides
    // them in turn.
    for rec in umr_adapters::usage::all_compatibility_records() {
        if rec.validate().is_ok() {
            registry.insert(rec);
        }
    }
    for rec in store.list_compatibility().map_err(map_store_err)? {
        if rec.validate().is_ok() {
            registry.insert(rec);
        }
    }
    Ok(registry.list().into_iter().cloned().collect())
}

fn cmd_integrations(store: &dyn UsageStore, json: bool) -> UmrResult<i32> {
    let records = collect_integrations(store)?;
    if json {
        let data = serde_json::to_value(&records)
            .map_err(|e| Error::operational(format!("failed to serialize integrations: {e}")))?;
        emit_json(
            "usage integrations",
            json!({"integrations": data, "count": records.len()}),
        )?;
    } else {
        println!("{}", render_integrations_human(&records));
    }
    Ok(0)
}

fn cmd_adapters(store: &dyn UsageStore, json: bool) -> UmrResult<i32> {
    let records = collect_integrations(store)?;
    let ids = umr_adapters::usage::adapter_ids();
    if json {
        let data = serde_json::to_value(&records)
            .map_err(|e| Error::operational(format!("failed to serialize adapters: {e}")))?;
        emit_json(
            "usage adapters",
            json!({
                "adapters": ids,
                "integrations": data,
                "count": records.len(),
            }),
        )?;
    } else {
        println!("{}", render_integrations_human(&records));
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// Adapter ingest (`umr usage ingest`)
// ---------------------------------------------------------------------------

struct IngestRequest {
    adapter: String,
    path: Option<PathBuf>,
    home: Option<PathBuf>,
    since: Option<String>,
    limit: Option<usize>,
    dry_run: bool,
}

#[derive(Debug, Clone)]
struct IngestAdapterReport {
    adapter_id: String,
    detection: Value,
    events_parsed: usize,
    inserted: usize,
    duplicates: usize,
    skipped: usize,
    malformed: usize,
    health: AdapterHealth,
    error: Option<String>,
}

impl IngestAdapterReport {
    fn to_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("adapter_id".into(), json!(self.adapter_id));
        obj.insert("detection".into(), self.detection.clone());
        obj.insert("events_parsed".into(), json!(self.events_parsed));
        obj.insert("inserted".into(), json!(self.inserted));
        obj.insert("duplicates".into(), json!(self.duplicates));
        obj.insert("skipped".into(), json!(self.skipped));
        obj.insert("malformed".into(), json!(self.malformed));
        obj.insert(
            "health".into(),
            serde_json::to_value(&self.health).unwrap_or(Value::Null),
        );
        if let Some(error) = &self.error {
            obj.insert("error".into(), json!(error));
        }
        Value::Object(obj)
    }
}

#[derive(Debug, Clone, Default)]
struct IngestTotals {
    parsed: usize,
    inserted: usize,
    duplicates: usize,
    skipped: usize,
    malformed: usize,
}

impl IngestTotals {
    fn to_value(&self) -> Value {
        json!({
            "parsed": self.parsed,
            "inserted": self.inserted,
            "duplicates": self.duplicates,
            "skipped": self.skipped,
            "malformed": self.malformed,
        })
    }
}

#[derive(Debug, Clone)]
struct IngestReport {
    dry_run: bool,
    recorded: bool,
    adapters: Vec<IngestAdapterReport>,
    totals: IngestTotals,
}

impl IngestReport {
    fn to_value(&self) -> Value {
        json!({
            "dry_run": self.dry_run,
            "recorded": self.recorded,
            "adapters": self.adapters.iter().map(IngestAdapterReport::to_value).collect::<Vec<_>>(),
            "totals": self.totals.to_value(),
        })
    }
}

#[derive(Debug)]
struct IngestOutcome {
    code: i32,
    aborted: bool,
    report: IngestReport,
}

fn process_home_dir() -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    None
}

fn detection_value(detection: &AdapterDetection) -> Value {
    let status = match detection.status {
        DetectionStatus::Available => "available",
        DetectionStatus::NoData => "no_data",
        DetectionStatus::Unsupported => "unsupported",
        DetectionStatus::Experimental => "experimental",
    };
    json!({
        "status": status,
        "source": detection.source_path,
        "reason": detection.detail,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_ingest_health(
    adapter_id: &str,
    schema_version: &str,
    at: &str,
    events_parsed: usize,
    malformed: usize,
    detection: &AdapterDetection,
    error: Option<&str>,
) -> AdapterHealth {
    let mut health = AdapterHealth::new(adapter_id, schema_version);
    health.last_run = Some(at.to_string());
    health.ok_count = events_parsed as u64;
    health.error_count = malformed as u64 + u64::from(error.is_some());
    health.status = Some(
        if error.is_some() {
            "error"
        } else if malformed > 0 {
            "degraded"
        } else if detection.status == DetectionStatus::NoData && events_parsed == 0 {
            "no_data"
        } else {
            "ok"
        }
        .to_string(),
    );
    health.last_error = error.map(str::to_string).or_else(|| {
        if malformed > 0 {
            Some(format!("{malformed} malformed line(s) skipped"))
        } else {
            None
        }
    });
    health
}

fn import_adapter_from_path(
    adapter_id: &str,
    path: &Path,
) -> Result<ImportBatch, umr_usage::UsageError> {
    match adapter_id {
        "pi" => umr_adapters::usage::pi::import_from_path(path),
        "opencode" => umr_adapters::usage::opencode::import_from_path(path),
        "claude-code" => umr_adapters::usage::claude::import_from_path(path),
        "codex" => umr_adapters::usage::codex::import_from_path(path),
        "gemini-cli" => umr_adapters::usage::gemini::import_from_path(path),
        "aider" => umr_adapters::usage::aider::import_from_path(path),
        "copilot-cli" => umr_adapters::usage::copilot_cli::import_from_path(path),
        "antigravity" => umr_adapters::usage::antigravity::import_from_path(path),
        other => Err(umr_usage::UsageError::Validation(format!(
            "unknown adapter '{other}'"
        ))),
    }
}

fn apply_since_limit(batch: &mut ImportBatch, since: Option<&str>, limit: Option<usize>) {
    if let Some(since_secs) = since.and_then(parse_rfc3339_utc_epoch_secs) {
        batch.events.retain(|event| {
            let at = event
                .usage
                .as_ref()
                .map(|usage| usage.occurred_at.as_str())
                .or(event.occurred_at.as_deref());
            match at.and_then(parse_rfc3339_utc_epoch_secs) {
                Some(secs) => secs >= since_secs,
                None => true,
            }
        });
    }
    if let Some(limit) = limit {
        batch.events.truncate(limit);
    }
}

fn is_malformed_diagnostic(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "invalid json line skipped",
        "non-object json line skipped",
        "non-object gemini cli session json skipped",
        "invalid or truncated gemini cli session json skipped",
        "gemini cli session missing messages array",
        "missing sessionid and source file name",
        "gemini message tokens is not an object",
        "gemini message missing valid timestamp",
        "hook event missing usable timestamp",
        "token_count event missing valid timestamp",
        "usage entry missing usage object",
        "usage-bearing entry missing valid timestamp",
        "usage-bearing analytics record missing valid timestamp",
        "opencode session table unavailable",
        "opencode message table unavailable",
        "opencode message row has unreadable data json",
        "non-object opencode session row skipped",
        "opencode session row missing id skipped",
        "opencode sessions field is not an array/object",
        "non-object opencode message row skipped",
        "opencode message row missing data object skipped",
        "opencode assistant message missing valid timestamp skipped",
        "opencode assistant message timestamp out of range skipped",
        "opencode messages field is not an array",
        "opencode session totals missing valid timestamp skipped",
        "opencode session totals timestamp out of range skipped",
        "non-object opencode export message skipped",
        "opencode export assistant missing valid timestamp skipped",
        "opencode export assistant timestamp out of range skipped",
        "opencode export messages field is not an array",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

#[allow(clippy::too_many_arguments)]
fn build_ingest_report(
    store: &dyn UsageStore,
    adapters: Vec<Box<dyn AgentUsageAdapter>>,
    home: &Path,
    path: Option<&Path>,
    since: Option<&str>,
    limit: Option<usize>,
    dry_run: bool,
    recorded: bool,
) -> UmrResult<IngestReport> {
    let now = now_rfc3339_utc();
    let mut reports: Vec<IngestAdapterReport> = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        let adapter_id = adapter.adapter_id().to_string();
        let detection = adapter.detect(home);
        let schema_version = adapter.schema_version().to_string();
        let mut events_parsed = 0usize;
        let mut inserted = 0usize;
        let mut duplicates = 0usize;
        let mut skipped = 0usize;
        let mut malformed = 0usize;
        let mut error: Option<String> = None;

        let import_result = match path {
            Some(path) => import_adapter_from_path(&adapter_id, path).map(|mut batch| {
                apply_since_limit(&mut batch, since, limit);
                batch
            }),
            None => adapter.import(&ImportContext {
                home: home.to_path_buf(),
                since: since.map(str::to_string),
                dry_run,
                limit,
            }),
        };
        match import_result {
            Ok(batch) => {
                events_parsed = batch.events.len();
                malformed = batch
                    .diagnostics
                    .iter()
                    .filter(|d| is_malformed_diagnostic(&d.message))
                    .count()
                    .min(batch.skipped);
                skipped = batch.skipped.saturating_sub(malformed);
                if recorded && !batch.events.is_empty() {
                    for chunk in batch.events.chunks(MAX_INGEST_BATCH) {
                        match store.ingest(chunk.to_vec()) {
                            Ok(report) => {
                                inserted += report.inserted;
                                duplicates += report.duplicates;
                            }
                            Err(err) => {
                                error = Some(format!("failed to record events: {err}"));
                                break;
                            }
                        }
                    }
                }
            }
            Err(err) => {
                error = Some(err.to_string());
            }
        }

        let health = build_ingest_health(
            &adapter_id,
            &schema_version,
            &now,
            events_parsed,
            malformed,
            &detection,
            error.as_deref(),
        );
        if recorded {
            store
                .upsert_adapter_health(health.clone())
                .map_err(map_store_err)?;
            if store
                .get_compatibility(&adapter_id)
                .map_err(map_store_err)?
                .is_none()
            {
                let rec = adapter.compatibility();
                if rec.validate().is_ok() {
                    store.upsert_compatibility(rec).map_err(map_store_err)?;
                }
            }
        }

        reports.push(IngestAdapterReport {
            adapter_id,
            detection: detection_value(&detection),
            events_parsed,
            inserted,
            duplicates,
            skipped,
            malformed,
            health,
            error,
        });
    }
    let totals = IngestTotals {
        parsed: reports.iter().map(|r| r.events_parsed).sum(),
        inserted: reports.iter().map(|r| r.inserted).sum(),
        duplicates: reports.iter().map(|r| r.duplicates).sum(),
        skipped: reports.iter().map(|r| r.skipped).sum(),
        malformed: reports.iter().map(|r| r.malformed).sum(),
    };
    Ok(IngestReport {
        dry_run,
        recorded,
        adapters: reports,
        totals,
    })
}

fn run_usage_ingest(
    store: &dyn UsageStore,
    reg: &Registry,
    request: &IngestRequest,
    yes: bool,
    reader: &mut dyn BufRead,
) -> UmrResult<IngestOutcome> {
    let adapter_choice = request.adapter.trim();
    let adapters: Vec<Box<dyn AgentUsageAdapter>> = if adapter_choice.eq_ignore_ascii_case("all") {
        umr_adapters::usage::all_importers()
    } else {
        match umr_adapters::usage::importer_for(adapter_choice) {
            Some(adapter) => vec![adapter],
            None => {
                return Err(Error::validation(format!(
                    "unknown adapter '{}'; known adapters: all, {}",
                    adapter_choice,
                    umr_adapters::usage::adapter_ids().join(", ")
                )));
            }
        }
    };
    let since = request
        .since
        .as_deref()
        .map(|v| normalize_timestamp("--since", v, false))
        .transpose()?;
    let home = match &request.home {
        Some(home) => home.clone(),
        None => process_home_dir().ok_or_else(|| {
            Error::validation("home directory could not be determined; pass --home or set HOME")
        })?,
    };
    if !request.dry_run && !reg.settings.usage.import_agent_sessions {
        return Err(Error::validation(
            "import_agent_sessions is disabled; enable it in Settings or pass dry_run",
        ));
    }
    let recorded = !request.dry_run && reg.settings.record_usage_history;
    if !request.dry_run && reg.settings.record_usage_history {
        let target = if adapter_choice.eq_ignore_ascii_case("all") {
            "all adapters".to_string()
        } else {
            adapter_choice.to_string()
        };
        let action = format!("Import usage events from local agent session data ({target})?");
        if !prompt_confirm(&action, yes, reader) {
            let report = build_ingest_report(
                store,
                Vec::new(),
                &home,
                request.path.as_deref(),
                since.as_deref(),
                request.limit,
                request.dry_run,
                false,
            )?;
            return Ok(IngestOutcome {
                code: 1,
                aborted: true,
                report,
            });
        }
    }
    let report = build_ingest_report(
        store,
        adapters,
        &home,
        request.path.as_deref(),
        since.as_deref(),
        request.limit,
        request.dry_run,
        recorded,
    )?;
    Ok(IngestOutcome {
        code: 0,
        aborted: false,
        report,
    })
}

fn cmd_ingest(
    store: &dyn UsageStore,
    registry_path: &Path,
    request: IngestRequest,
    yes: bool,
    json: bool,
) -> UmrResult<i32> {
    let reg = load_or_new(registry_path)?;
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    let outcome = run_usage_ingest(store, &reg, &request, yes, &mut lock)?;
    if json {
        let mut data = outcome.report.to_value();
        if outcome.aborted {
            if let Some(obj) = data.as_object_mut() {
                obj.insert("aborted".into(), json!(true));
            }
        }
        emit_json("usage ingest", data)?;
    } else if outcome.aborted {
        println!("Aborted; no usage events imported.");
    } else {
        println!("{}", render_ingest_human(&outcome.report));
    }
    Ok(outcome.code)
}

fn render_ingest_human(report: &IngestReport) -> String {
    let mut out = String::new();
    if report.dry_run {
        out.push_str("Dry run: no usage events were written.\n");
    } else if !report.recorded {
        out.push_str("record_usage_history is disabled: no usage events were written.\n");
    }
    let rows: Vec<Vec<String>> = report
        .adapters
        .iter()
        .map(|adapter| {
            let status = adapter
                .detection
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            vec![
                adapter.adapter_id.clone(),
                status,
                adapter.events_parsed.to_string(),
                adapter.inserted.to_string(),
                adapter.duplicates.to_string(),
                adapter.skipped.to_string(),
                adapter.malformed.to_string(),
                adapter.error.clone().unwrap_or_else(|| "—".to_string()),
            ]
        })
        .collect();
    out.push_str(&render_table(
        &[
            "Adapter",
            "Detection",
            "Parsed",
            "Inserted",
            "Duplicates",
            "Skipped",
            "Malformed",
            "Error",
        ],
        &rows,
    ));
    out.push_str(&format!(
        "Totals: parsed={} inserted={} duplicates={} skipped={} malformed={}\n",
        report.totals.parsed,
        report.totals.inserted,
        report.totals.duplicates,
        report.totals.skipped,
        report.totals.malformed
    ));
    out
}

struct PruneOutcome {
    code: i32,
    aborted: bool,
    skipped: bool,
    policy: RetentionPolicy,
    report: PruneReport,
}

fn run_usage_prune(
    store: &dyn UsageStore,
    reg: &Registry,
    yes: bool,
    reader: &mut dyn BufRead,
) -> UmrResult<PruneOutcome> {
    let now = now_rfc3339_utc();
    let retention_days = reg.settings.usage.retention_days;
    let snapshot_retention_days = reg.settings.usage.snapshot_retention_days;
    let policy = RetentionPolicy::new(&now, retention_days, snapshot_retention_days);
    if policy.event_cutoff().is_none() && policy.snapshot_cutoff().is_none() {
        return Ok(PruneOutcome {
            code: 0,
            aborted: false,
            skipped: true,
            policy,
            report: PruneReport::default(),
        });
    }
    let action = format!(
        "Prune usage data older than configured retention (events: {}, snapshots: {})?",
        retention_days
            .map(|d| format!("{d} days"))
            .unwrap_or_else(|| "keep forever".to_string()),
        snapshot_retention_days
            .map(|d| format!("{d} days"))
            .unwrap_or_else(|| "keep forever".to_string())
    );
    if !prompt_confirm(&action, yes, reader) {
        return Ok(PruneOutcome {
            code: 1,
            aborted: true,
            skipped: false,
            policy,
            report: PruneReport::default(),
        });
    }
    let report = store.prune(&policy).map_err(map_store_err)?;
    Ok(PruneOutcome {
        code: 0,
        aborted: false,
        skipped: false,
        policy,
        report,
    })
}

fn cmd_prune(
    store: &dyn UsageStore,
    registry_path: &Path,
    yes: bool,
    json: bool,
) -> UmrResult<i32> {
    let reg = load_or_new(registry_path)?;
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    let outcome = run_usage_prune(store, &reg, yes, &mut lock)?;
    if json {
        let mut data = serde_json::to_value(&outcome.report)
            .map_err(|e| Error::operational(format!("failed to serialize prune report: {e}")))?;
        if let Some(obj) = data.as_object_mut() {
            obj.insert("total_pruned".into(), json!(outcome.report.total_pruned()));
            obj.insert("aborted".into(), json!(outcome.aborted));
            obj.insert("skipped".into(), json!(outcome.skipped));
            obj.insert(
                "policy".into(),
                json!({
                    "now": outcome.policy.now,
                    "retention_days": outcome.policy.retention_days,
                    "snapshot_retention_days": outcome.policy.snapshot_retention_days,
                }),
            );
        }
        emit_json("usage prune", data)?;
    } else if outcome.aborted {
        println!("Aborted; no usage data pruned.");
    } else if outcome.skipped {
        println!("Nothing to prune: no retention windows are configured.");
    } else {
        println!(
            "Pruned {} usage event(s), {} allowance snapshot(s), {} adapter event(s) ({} total).",
            outcome.report.events_pruned,
            outcome.report.snapshots_pruned,
            outcome.report.adapter_events_pruned,
            outcome.report.total_pruned()
        );
    }
    Ok(outcome.code)
}

// ---------------------------------------------------------------------------
// OpenRouter integration (`umr usage openrouter …`)
// ---------------------------------------------------------------------------

struct OpenRouterCliContext {
    http: Arc<dyn BillingHttp>,
    backend: Arc<dyn SecretStoreBackend>,
}

impl OpenRouterCliContext {
    fn default_transport() -> Self {
        Self {
            http: Arc::new(ReqwestBillingHttp::new()),
            backend: Arc::new(InMemorySecretStore::new()),
        }
    }
}

fn billing_secret_backend() -> Arc<dyn SecretStoreBackend> {
    #[cfg(feature = "keychain")]
    {
        umr_secrets::platform_secret_backend()
    }
    #[cfg(not(feature = "keychain"))]
    {
        Arc::new(InMemorySecretStore::new())
    }
}

fn cmd_opencode_go(
    store: &dyn UsageStore,
    registry_path: &Path,
    cmd: OpencodeGoCommand,
    json: bool,
) -> UmrResult<i32> {
    match cmd {
        OpencodeGoCommand::Poll { yes } => cmd_opencode_go_poll(store, registry_path, yes, json),
    }
}

fn cmd_opencode_go_poll(
    store: &dyn UsageStore,
    registry_path: &Path,
    yes: bool,
    json: bool,
) -> UmrResult<i32> {
    let reg = load_or_new(registry_path)?;
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    let action =
        "Poll the OpenCode Go usage endpoint now and store any new allowance snapshots + adapter health?";
    if !prompt_confirm(action, yes, &mut lock) {
        if !json {
            println!("Aborted; nothing stored.");
        }
        return Ok(1);
    }
    if !reg.settings.record_usage_history {
        return Err(Error::operational(
            "record_usage_history is disabled; enable it in registry settings",
        ));
    }
    let home = std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let adapter = umr_usage::billing::opencode_go::default_adapter(&home, billing_secret_backend());
    let http = ReqwestBillingHttp::new();
    let observed_at = now_rfc3339_utc();
    let result = adapter.poll_once(&http, &observed_at);
    let inserted = store
        .insert_allowance_snapshots(result.snapshots.clone())
        .map_err(map_store_err)?;
    store
        .upsert_adapter_health(result.health.clone())
        .map_err(map_store_err)?;
    let error_text = result.error.clone().map(|e| e.to_string());
    if json {
        emit_json(
            "usage opencode-go poll",
            json!({
                "observed_at": observed_at,
                "snapshots": result.snapshots.len(),
                "inserted": inserted,
                "health": result.health,
                "error": error_text,
            }),
        )?;
    } else {
        println!(
            "Polled OpenCode Go at {}: {} snapshot(s), {} new.",
            observed_at,
            result.snapshots.len(),
            inserted
        );
        if let Some(err) = &error_text {
            println!("Adapter error: {err}");
        }
    }
    Ok(0)
}

fn cmd_openrouter(
    store: &SqliteUsageStore,
    registry_path: &Path,
    cmd: OpenRouterCommand,
    json: bool,
) -> UmrResult<i32> {
    let reg = load_or_new(registry_path)?;
    let ctx = OpenRouterCliContext::default_transport();
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    run_openrouter_command(store, &reg, cmd, json, &ctx, &mut lock)
}

fn run_openrouter_command(
    store: &SqliteUsageStore,
    reg: &Registry,
    cmd: OpenRouterCommand,
    json: bool,
    ctx: &OpenRouterCliContext,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    match cmd {
        OpenRouterCommand::Status { validate } => cmd_or_status(store, validate, json, ctx),
        OpenRouterCommand::Connect {
            credential_ref,
            kind,
            label,
            no_validate,
            yes,
        } => cmd_or_connect(
            store,
            &credential_ref,
            &kind,
            label.as_deref(),
            no_validate,
            yes,
            json,
            ctx,
            reader,
        ),
        OpenRouterCommand::Rotate {
            credential_ref,
            kind,
            yes,
        } => cmd_or_rotate(store, &credential_ref, &kind, yes, json, ctx, reader),
        OpenRouterCommand::Revoke { yes } => cmd_or_revoke(store, yes, json, ctx, reader),
        OpenRouterCommand::SyncActivity {
            days,
            from,
            to,
            yes,
        } => cmd_or_sync_activity(
            store,
            reg,
            days,
            from.as_deref(),
            to.as_deref(),
            yes,
            json,
            ctx,
            reader,
        ),
        OpenRouterCommand::Generation {
            generation_id,
            apply,
            yes,
        } => cmd_or_generation(store, &generation_id, apply, yes, json, ctx, reader),
        OpenRouterCommand::Credits {
            sync,
            key_hash,
            yes,
        } => cmd_or_credits(store, sync, key_hash.as_deref(), yes, json, ctx, reader),
        OpenRouterCommand::Purchases { cmd } => match cmd {
            None => cmd_or_purchases_list(store, None, None, "usage openrouter purchases", json),
            Some(PurchasesCommand::List { from, to }) => {
                let from = from
                    .as_deref()
                    .map(|v| normalize_timestamp("--from", v, false))
                    .transpose()?;
                let to = to
                    .as_deref()
                    .map(|v| normalize_timestamp("--to", v, true))
                    .transpose()?;
                cmd_or_purchases_list(
                    store,
                    from.as_deref(),
                    to.as_deref(),
                    "usage openrouter purchases list",
                    json,
                )
            }
            Some(PurchasesCommand::Add {
                date,
                amount,
                currency,
                fee,
                kind,
                note,
                yes,
            }) => cmd_or_purchases_add(
                store,
                &date,
                amount,
                &currency,
                fee,
                &kind,
                note.as_deref(),
                yes,
                json,
                reader,
            ),
        },
        OpenRouterCommand::Reconcile {
            from,
            to,
            currency,
            period,
        } => cmd_or_reconcile(
            store,
            from.as_deref(),
            to.as_deref(),
            currency.as_deref(),
            period.as_deref(),
            json,
        ),
    }
}

fn openrouter_client(ctx: &OpenRouterCliContext) -> OpenRouterClient {
    OpenRouterClient::new(ctx.http.clone())
}

fn or_service_err(err: OpenRouterServiceError) -> Error {
    match err {
        OpenRouterServiceError::Validation(msg) => Error::validation(msg),
        OpenRouterServiceError::Auth(msg) => {
            Error::operational(format!("openrouter authentication error: {msg}"))
        }
        OpenRouterServiceError::InsufficientScope(msg) => {
            Error::operational(format!("openrouter insufficient scope: {msg}"))
        }
        OpenRouterServiceError::Revoked => Error::operational(
            "OpenRouter connection is revoked; reconnect before making OpenRouter calls",
        ),
        OpenRouterServiceError::ConnectionNotFound(_) => {
            Error::operational("OpenRouter connection not found; connect first")
        }
        OpenRouterServiceError::Api(message) => Error::operational(map_or_api_message(&message)),
        OpenRouterServiceError::Store(message) => {
            Error::operational(format!("usage store error: {message}"))
        }
        OpenRouterServiceError::Unsupported(message) => {
            Error::operational(format!("openrouter operation unsupported: {message}"))
        }
    }
}

fn map_or_api_message(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.contains("unauthorized") || lower.contains("http 401") {
        "openrouter authentication failed (HTTP 401)"
    } else if lower.contains("insufficient scope") || lower.contains("http 403") {
        "OpenRouter key lacks scope for this endpoint (HTTP 403)"
    } else if lower.contains("payment required") || lower.contains("http 402") {
        "OpenRouter payment required (HTTP 402)"
    } else if lower.contains("not found") || lower.contains("http 404") {
        "OpenRouter resource not found (HTTP 404)"
    } else if lower.contains("rate limited") || lower.contains("http 429") {
        "OpenRouter rate limit exceeded (HTTP 429)"
    } else if lower.contains("server error") || lower.contains("http 5") {
        "OpenRouter server error"
    } else if lower.contains("unsupported") {
        "OpenRouter operation unsupported"
    } else if lower.contains("parse error") {
        "OpenRouter response could not be parsed"
    } else if lower.contains("transport error") {
        "OpenRouter transport error"
    } else if lower.contains("configuration error") {
        "OpenRouter request configuration error"
    } else {
        "OpenRouter API request failed"
    }
}

fn or_api_err(err: OpenRouterApiError) -> Error {
    Error::operational(map_or_api_message(&err.to_string()))
}

fn or_store_err(err: impl std::fmt::Display) -> Error {
    Error::operational(format!("usage store error: {err}"))
}

fn or_emit(json: bool, command: &str, value: Value, human: String) -> UmrResult<()> {
    if json {
        emit_json(command, value)?;
    } else {
        println!("{human}");
    }
    Ok(())
}

fn or_aborted(json: bool, command: &str, human: &str) -> UmrResult<i32> {
    or_emit(
        json,
        command,
        json!({"aborted": true, "changed": false}),
        human.to_string(),
    )?;
    Ok(1)
}

fn or_current_connection(store: &SqliteUsageStore) -> UmrResult<Option<OpenRouterConnection>> {
    let connections = store.list_openrouter_connections().map_err(or_store_err)?;
    Ok(connections.into_iter().last())
}

fn or_require_connection(store: &SqliteUsageStore) -> UmrResult<OpenRouterConnection> {
    or_current_connection(store)?.ok_or_else(|| {
        Error::operational(
            "OpenRouter connection is not configured; connect with a SecretRef first",
        )
    })
}

fn or_credential_for(
    store: &SqliteUsageStore,
    client: &OpenRouterClient,
    ctx: &OpenRouterCliContext,
    endpoint: OpenRouterEndpoint,
    connection: &OpenRouterConnection,
) -> UmrResult<OpenRouterCredential> {
    let service = OpenRouterConnectionService::new(client, store, ctx.backend.clone());
    let credential = service
        .credential_for_connection(&connection.id)
        .map_err(or_service_err)?;
    let kind =
        OpenRouterKeyKind::parse_str(&connection.auth_kind).unwrap_or(OpenRouterKeyKind::Unknown);
    if !endpoint.accepts_kind(kind) {
        let message = if endpoint.requires_management_key() {
            "OpenRouter management key required for this endpoint (connect a management key)"
        } else {
            "OpenRouter inference key required for this endpoint; management keys are never used for inference calls"
        };
        return Err(Error::operational(message));
    }
    Ok(credential)
}

fn validate_or_secret_ref(raw: &str) -> UmrResult<String> {
    let trimmed = raw.trim();
    let reference = parse_secret_ref(trimmed).ok_or_else(|| {
        Error::validation(
            "credential_ref must be a SecretRef such as environment:OPENROUTER_API_KEY or keychain:umr/openrouter; raw API keys are never accepted",
        )
    })?;
    if !matches!(
        reference.store,
        SecretStore::Environment | SecretStore::Keychain
    ) {
        return Err(Error::validation(
            "credential_ref must use the environment: or keychain: store",
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_or_kind(raw: &str) -> UmrResult<Option<String>> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(None),
        "inference" => Ok(Some("inference".to_string())),
        "management" => Ok(Some("management".to_string())),
        _ => Err(Error::validation(
            "--kind must be 'inference', 'management' or 'auto'",
        )),
    }
}

fn validate_or_date_arg(field: &str, value: &str) -> UmrResult<String> {
    let trimmed = value.trim();
    if trimmed.len() == 10 && is_valid_rfc3339_utc(&format!("{trimmed}T00:00:00Z")) {
        Ok(trimmed.to_string())
    } else {
        Err(Error::validation(format!(
            "{field} must be a valid YYYY-MM-DD date"
        )))
    }
}

fn validate_or_generation_id(id: &str) -> UmrResult<String> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return Err(Error::validation(
            "generation id must be a non-empty string of at most 256 characters",
        ));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(Error::validation(
            "generation id must not contain whitespace or control characters",
        ));
    }
    Ok(trimmed.to_string())
}

fn or_money_nanos(field: &str, value: f64, positive: bool) -> UmrResult<i64> {
    if !value.is_finite() {
        return Err(Error::validation(format!(
            "{field} must be a finite number"
        )));
    }
    let nanos = major_units_to_nanos(value).ok_or_else(|| {
        Error::validation(format!(
            "{field} must be a non-negative amount convertible to nano-units"
        ))
    })?;
    if positive && nanos <= 0 {
        return Err(Error::validation(format!(
            "{field} must be greater than zero"
        )));
    }
    Ok(nanos)
}

fn openrouter_unconfigured_value() -> Value {
    json!({
        "configured": false,
        "secret_ref": Value::Null,
        "credential_ref": Value::Null,
        "kind": Value::Null,
        "auth_kind": Value::Null,
        "status": "not_configured",
        "auth_status": "not_connected",
        "scopes": [],
        "capabilities": Value::Null,
        "last_checked": Value::Null,
        "last_verified_at": Value::Null,
        "rotated_at": Value::Null,
        "revoked_at": Value::Null,
        "last_error": Value::Null,
        "secret_ref_only": true,
        "revoked": false,
        "management_available": false,
        "note": "OpenRouter is optional and not configured; no network calls are made until a connection is stored.",
    })
}

fn openrouter_status_value(report: &OpenRouterConnectionStatusReport) -> Value {
    let revoked = report.status == "revoked";
    let auth_status = report
        .auth_status
        .map(|s| s.as_str().to_string())
        .unwrap_or_else(|| {
            if revoked {
                "revoked".to_string()
            } else if report.status == "active" {
                "configured".to_string()
            } else {
                report.status.clone()
            }
        });
    json!({
        "configured": true,
        "id": report.id,
        "provider_id": report.provider_id,
        "label": report.label,
        "secret_ref": report.secret_ref,
        "credential_ref": report.secret_ref,
        "kind": report.auth_kind,
        "auth_kind": report.auth_kind,
        "status": report.status,
        "auth_status": auth_status,
        "scopes": report.scopes,
        "capabilities": report.capabilities,
        "last_checked": report.last_verified_at,
        "last_verified_at": report.last_verified_at,
        "rotated_at": report.rotated_at,
        "revoked_at": report.revoked_at,
        "last_error": report.last_error,
        "external_key_action": report.external_key_action,
        "secret_ref_only": report.secret_ref_only,
        "revoked": revoked,
        "management_available": report.auth_kind == "management" && !revoked,
    })
}

fn cmd_or_status(
    store: &SqliteUsageStore,
    validate: bool,
    json: bool,
    ctx: &OpenRouterCliContext,
) -> UmrResult<i32> {
    let value = match or_current_connection(store)? {
        None => openrouter_unconfigured_value(),
        Some(connection) => {
            let client = openrouter_client(ctx);
            let service = OpenRouterConnectionService::new(&client, store, ctx.backend.clone());
            let report = if validate {
                service
                    .validate_auth(&connection.id, &now_rfc3339_utc())
                    .map_err(or_service_err)?
            } else {
                service.status(&connection.id).map_err(or_service_err)?
            };
            openrouter_status_value(&report)
        }
    };
    let human = render_or_status_human(&value);
    or_emit(json, "usage openrouter status", value, human)?;
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_or_connect(
    store: &SqliteUsageStore,
    credential_ref: &str,
    kind: &str,
    label: Option<&str>,
    no_validate: bool,
    yes: bool,
    json: bool,
    ctx: &OpenRouterCliContext,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let secret_ref = validate_or_secret_ref(credential_ref)?;
    let auth_kind = parse_or_kind(kind)?.unwrap_or_else(|| "inference".to_string());
    let action = format!("Store OpenRouter connection using SecretRef {secret_ref} ({auth_kind})?");
    if !prompt_confirm(&action, yes, reader) {
        return or_aborted(
            json,
            "usage openrouter connect",
            "Aborted; no OpenRouter connection changed.",
        );
    }
    let existing = or_current_connection(store)?;
    let request = OpenRouterConnectRequest {
        id: existing.as_ref().map(|c| c.id.clone()),
        label: label.map(str::to_string),
        secret_ref,
        auth_kind,
        scopes: Vec::new(),
        validate: !no_validate,
    };
    let client = openrouter_client(ctx);
    let service = OpenRouterConnectionService::new(&client, store, ctx.backend.clone());
    let report = service
        .connect(&request, &now_rfc3339_utc())
        .map_err(or_service_err)?;
    let value = openrouter_status_value(&report);
    let human = render_or_status_human(&value);
    or_emit(json, "usage openrouter connect", value, human)?;
    Ok(0)
}

fn cmd_or_rotate(
    store: &SqliteUsageStore,
    credential_ref: &str,
    kind: &str,
    yes: bool,
    json: bool,
    ctx: &OpenRouterCliContext,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let new_ref = validate_or_secret_ref(credential_ref)?;
    let requested_kind = parse_or_kind(kind)?;
    let connection = or_current_connection(store)?.ok_or_else(|| {
        Error::operational("no OpenRouter connection configured; connect before rotating")
    })?;
    let action = format!("Rotate OpenRouter connection to SecretRef {new_ref}?");
    if !prompt_confirm(&action, yes, reader) {
        return or_aborted(
            json,
            "usage openrouter rotate",
            "Aborted; no OpenRouter connection changed.",
        );
    }
    let client = openrouter_client(ctx);
    let service = OpenRouterConnectionService::new(&client, store, ctx.backend.clone());
    let now = now_rfc3339_utc();
    if let Some(new_kind) = requested_kind.as_deref() {
        if new_kind != connection.auth_kind {
            if connection.status == "revoked" {
                return Err(or_service_err(OpenRouterServiceError::Revoked));
            }
            let scopes = connection
                .scopes_json
                .as_ref()
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let request = OpenRouterConnectRequest {
                id: Some(connection.id.clone()),
                label: connection.label.clone(),
                secret_ref: new_ref,
                auth_kind: new_kind.to_string(),
                scopes,
                validate: true,
            };
            service.connect(&request, &now).map_err(or_service_err)?;
            let mut updated = store
                .get_openrouter_connection(&connection.id)
                .map_err(or_store_err)?
                .ok_or_else(|| Error::operational("OpenRouter connection disappeared"))?;
            updated.rotated_at = Some(now.clone());
            store
                .upsert_openrouter_connection(updated)
                .map_err(or_store_err)?;
            let report = service.status(&connection.id).map_err(or_service_err)?;
            let value = openrouter_status_value(&report);
            let human = render_or_status_human(&value);
            or_emit(json, "usage openrouter rotate", value, human)?;
            return Ok(0);
        }
    }
    let report = service
        .rotate(&connection.id, &new_ref, &now)
        .map_err(or_service_err)?;
    let mut value = openrouter_status_value(&report);
    if let Some(obj) = value.as_object_mut() {
        obj.insert("rotated".into(), Value::Bool(true));
    }
    let human = render_or_status_human(&value);
    or_emit(json, "usage openrouter rotate", value, human)?;
    Ok(0)
}

fn cmd_or_revoke(
    store: &SqliteUsageStore,
    yes: bool,
    json: bool,
    ctx: &OpenRouterCliContext,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let connection = or_current_connection(store)?.ok_or_else(|| {
        Error::operational("no OpenRouter connection configured; nothing to revoke")
    })?;
    if !prompt_confirm(
        "Revoke the stored OpenRouter connection locally?",
        yes,
        reader,
    ) {
        return or_aborted(
            json,
            "usage openrouter revoke",
            "Aborted; no OpenRouter connection changed.",
        );
    }
    let client = openrouter_client(ctx);
    let service = OpenRouterConnectionService::new(&client, store, ctx.backend.clone());
    let report = service
        .revoke(&connection.id, &now_rfc3339_utc())
        .map_err(or_service_err)?;
    let mut value = openrouter_status_value(&report);
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "note".into(),
            json!("connection revoked locally; no OpenRouter-side key was disabled or deleted automatically"),
        );
    }
    let human = render_or_status_human(&value);
    or_emit(json, "usage openrouter revoke", value, human)?;
    Ok(0)
}

fn openrouter_sync_activity_value(report: &ActivityImportReport) -> Value {
    let mut value = serde_json::to_value(report).unwrap_or_else(|_| json!({}));
    if let Some(obj) = value.as_object_mut() {
        let range = json!({
            "from": report.requested_from,
            "to": report.requested_to,
        });
        obj.insert("range".into(), range.clone());
        obj.insert("date_range".into(), range);
        obj.insert(
            "outside_window".into(),
            serde_json::to_value(&report.outside_window_dates).unwrap_or(Value::Null),
        );
        obj.insert("is_aggregate_only".into(), Value::Bool(true));
    }
    value
}

#[allow(clippy::too_many_arguments)]
fn cmd_or_sync_activity(
    store: &SqliteUsageStore,
    reg: &Registry,
    days: Option<usize>,
    from: Option<&str>,
    to: Option<&str>,
    yes: bool,
    json: bool,
    ctx: &OpenRouterCliContext,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let from = from
        .map(|v| validate_or_date_arg("--from", v))
        .transpose()?;
    let to = to.map(|v| validate_or_date_arg("--to", v)).transpose()?;
    if days.is_some() && (from.is_some() || to.is_some()) {
        return Err(Error::validation(
            "use either --days or --from/--to, not both",
        ));
    }
    if let Some(days) = days {
        if days == 0 {
            return Err(Error::validation("--days must be >= 1"));
        }
    }
    if !prompt_confirm(
        "Sync OpenRouter /activity aggregates into the usage ledger?",
        yes,
        reader,
    ) {
        return or_aborted(
            json,
            "usage openrouter sync-activity",
            "Aborted; no OpenRouter activity aggregates changed.",
        );
    }
    let client = openrouter_client(ctx);
    let connection = or_require_connection(store)?;
    let credential = or_credential_for(
        store,
        &client,
        ctx,
        OpenRouterEndpoint::Activity,
        &connection,
    )?;
    let options = ActivityImportOptions {
        record_usage_history: reg.settings.record_usage_history,
        ..ActivityImportOptions::default()
    };
    let importer = OpenRouterActivityImporter::new(&client, store);
    let now = now_rfc3339_utc();
    let report = match (from.as_deref(), to.as_deref()) {
        (Some(from), Some(to)) => importer.sync_range(&credential, from, to, &options, &now),
        (Some(from), None) => importer.sync_range(&credential, from, from, &options, &now),
        (None, Some(to)) => importer.sync_range(&credential, to, to, &options, &now),
        (None, None) => importer.sync_last_completed_days(
            &credential,
            days.unwrap_or(DEFAULT_INCREMENTAL_DAYS),
            &options,
            &now,
        ),
    }
    .map_err(or_service_err)?;
    let value = openrouter_sync_activity_value(&report);
    let human = render_or_sync_activity_human(&value);
    or_emit(json, "usage openrouter sync-activity", value, human)?;
    Ok(0)
}

fn openrouter_backfill_value(report: &BackfillReport) -> Value {
    let report_value = serde_json::to_value(report).unwrap_or_else(|_| json!({}));
    let mut value = report_value.clone();
    if let Some(obj) = value.as_object_mut() {
        obj.insert("dry_run".into(), Value::Bool(false));
        obj.insert(
            "enriched".into(),
            Value::Bool(report.enriched_event || report.created_event),
        );
        obj.insert("report".into(), report_value);
    }
    value
}

fn cmd_or_generation(
    store: &SqliteUsageStore,
    generation_id: &str,
    apply: bool,
    yes: bool,
    json: bool,
    ctx: &OpenRouterCliContext,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let id = validate_or_generation_id(generation_id)?;
    if apply
        && !prompt_confirm(
            &format!("Apply OpenRouter generation {id} into the usage ledger?"),
            yes,
            reader,
        )
    {
        return or_aborted(
            json,
            "usage openrouter generation",
            "Aborted; no generation link or usage event changed.",
        );
    }
    let client = openrouter_client(ctx);
    let connection = or_require_connection(store)?;
    let credential = or_credential_for(
        store,
        &client,
        ctx,
        OpenRouterEndpoint::Generation,
        &connection,
    )?;
    if !apply {
        let generation = client
            .get_generation(&credential, &id)
            .map_err(or_api_err)?;
        let value = json!({
            "generation_id": id,
            "generation": generation,
            "read_only": true,
        });
        let human = render_or_generation_read_human(&value);
        or_emit(json, "usage openrouter generation", value, human)?;
        return Ok(0);
    }
    let backfill = OpenRouterGenerationBackfill::new(&client, store);
    let report = backfill
        .lookup_and_apply(&credential, &id, &now_rfc3339_utc())
        .map_err(or_service_err)?;
    let value = openrouter_backfill_value(&report);
    let human = render_or_backfill_human(&value);
    or_emit(json, "usage openrouter generation", value, human)?;
    Ok(0)
}

fn openrouter_credits_list_value(store: &SqliteUsageStore) -> UmrResult<Value> {
    let snapshots = store.list_credits_snapshots(50).map_err(or_store_err)?;
    let latest = store.latest_credits_snapshot().map_err(or_store_err)?;
    let count = snapshots.len();
    let has_grants = latest
        .as_ref()
        .is_some_and(|s| s.grant_credits_nanos.is_some() || s.grant_usage_nanos.is_some());
    Ok(json!({
        "snapshots": snapshots,
        "latest": latest,
        "count": count,
        "snapshot_count": count,
        "has_grants": has_grants,
        "lifetime_caveat": "GET /credits returns lifetime account totals (no period dimension); grant fields are active-only and remaining balance is a snapshot asset, not an expense.",
        "currencies_never_mixed": true,
    }))
}

fn openrouter_credits_sync_value(
    credits: &CreditsSnapshotReport,
    key: &KeySnapshotReport,
) -> Value {
    let credits_value = serde_json::to_value(credits).unwrap_or_else(|_| json!({}));
    let mut value = credits_value.clone();
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "key".into(),
            serde_json::to_value(key).unwrap_or(Value::Null),
        );
        obj.insert("credits".into(), credits_value);
    }
    value
}

fn cmd_or_credits(
    store: &SqliteUsageStore,
    sync: bool,
    key_hash: Option<&str>,
    yes: bool,
    json: bool,
    ctx: &OpenRouterCliContext,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    if !sync {
        let value = openrouter_credits_list_value(store)?;
        let human = render_or_credits_human(&value);
        or_emit(json, "usage openrouter credits", value, human)?;
        return Ok(0);
    }
    if !prompt_confirm(
        "Fetch OpenRouter /credits and /key and store a balance snapshot?",
        yes,
        reader,
    ) {
        return or_aborted(
            json,
            "usage openrouter credits",
            "Aborted; no credits snapshot recorded.",
        );
    }
    let client = openrouter_client(ctx);
    let connection = or_require_connection(store)?;
    let credential = or_credential_for(
        store,
        &client,
        ctx,
        OpenRouterEndpoint::Credits,
        &connection,
    )?;
    let service = OpenRouterCreditsService::new(&client, store);
    let (credits, key) = service
        .capture_all(&credential, key_hash, &now_rfc3339_utc())
        .map_err(or_service_err)?;
    let value = openrouter_credits_sync_value(&credits, &key);
    let human = render_or_credits_human(&value);
    or_emit(json, "usage openrouter credits", value, human)?;
    Ok(0)
}

fn openrouter_purchases_list_value(
    store: &SqliteUsageStore,
    from: Option<&str>,
    to: Option<&str>,
) -> UmrResult<Value> {
    let service = OpenRouterPurchaseService::new(store);
    let purchases = service.list_purchases(from, to).map_err(or_service_err)?;
    let count = purchases.len();
    Ok(json!({
        "purchases": purchases,
        "rows": purchases,
        "count": count,
    }))
}

fn cmd_or_purchases_list(
    store: &SqliteUsageStore,
    from: Option<&str>,
    to: Option<&str>,
    command: &str,
    json: bool,
) -> UmrResult<i32> {
    let value = openrouter_purchases_list_value(store, from, to)?;
    let human = render_or_purchases_human(&value);
    or_emit(json, command, value, human)?;
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_or_purchases_add(
    store: &SqliteUsageStore,
    date: &str,
    amount: f64,
    currency: &str,
    fee: Option<f64>,
    kind: &str,
    note: Option<&str>,
    yes: bool,
    json: bool,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let purchased_at = normalize_timestamp("--date", date, false)?;
    let credit_amount_nanos = or_money_nanos("--amount", amount, true)?;
    let platform_fee_nanos = fee
        .map(|value| or_money_nanos("--fee", value, false))
        .transpose()?;
    let currency = currency.trim().to_ascii_uppercase();
    if currency.is_empty() {
        return Err(Error::validation("--currency must not be empty"));
    }
    if !is_valid_currency(&currency) {
        return Err(Error::validation(
            "--currency must be a 3-letter ISO-4217 code",
        ));
    }
    let source = match kind.trim().to_ascii_lowercase().as_str() {
        "" | "manual" => "manual".to_string(),
        "csv" => "csv".to_string(),
        "mpp" | "mpp_purchase" => "mpp_purchase".to_string(),
        _ => {
            return Err(Error::validation(
                "--kind must be one of: manual, csv, mpp_purchase",
            ))
        }
    };
    let action = format!("Record OpenRouter credit purchase ({currency})?");
    if !prompt_confirm(&action, yes, reader) {
        return or_aborted(
            json,
            "usage openrouter purchases add",
            "Aborted; no OpenRouter purchase recorded.",
        );
    }
    let now = now_rfc3339_utc();
    let purchase = OpenRouterCreditPurchase {
        id: String::new(),
        idempotency_key: None,
        external_id: None,
        purchased_at,
        credit_amount_nanos,
        platform_fee_nanos,
        total_charged_nanos: None,
        currency,
        source,
        notes: note.map(str::to_string),
        raw_source_json: None,
        recorded_at: now.clone(),
    };
    let service = OpenRouterPurchaseService::new(store);
    let report = service
        .record_purchase(purchase, &now)
        .map_err(or_service_err)?;
    let mut value = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
    if let Some(obj) = value.as_object_mut() {
        obj.insert("recorded".into(), Value::Bool(true));
        obj.insert("confirm".into(), Value::Bool(true));
    }
    let human = if report.duplicate {
        "Purchase already recorded (duplicate); no new row inserted.".to_string()
    } else {
        format!(
            "Recorded OpenRouter purchase {} {} (source {}).",
            report.purchase.currency,
            format_amount_nanos(report.purchase.credit_amount_nanos),
            report.purchase.source
        )
    };
    or_emit(json, "usage openrouter purchases add", value, human)?;
    Ok(0)
}

fn openrouter_augment_reconciliation(value: &mut Value, report: &OpenRouterReconciliationReport) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if let Some(activity) = obj.get_mut("activity").and_then(Value::as_object_mut) {
        activity.insert(
            "usage".into(),
            serde_json::to_value(&report.activity.credits_used).unwrap_or(Value::Null),
        );
        activity.insert(
            "coverage_window".into(),
            json!({
                "from": report.activity.coverage.api_window_start,
                "to": report.activity.coverage.api_window_end,
            }),
        );
    }
    if let Some(generations) = obj.get_mut("generations").and_then(Value::as_object_mut) {
        generations.insert(
            "recorded_cost".into(),
            serde_json::to_value(&report.generations.payg_actual).unwrap_or(Value::Null),
        );
    }
    if let Some(credits) = obj.get_mut("credits").and_then(Value::as_object_mut) {
        credits.insert(
            "consumed".into(),
            serde_json::to_value(&report.financials.credits_consumed).unwrap_or(Value::Null),
        );
        credits.insert(
            "remaining_balance".into(),
            serde_json::to_value(&report.credits.remaining_credit).unwrap_or(Value::Null),
        );
    }
    if let Some(purchases) = obj.get_mut("purchases").and_then(Value::as_object_mut) {
        purchases.insert(
            "platform_fee".into(),
            serde_json::to_value(&report.purchases.platform_fees).unwrap_or(Value::Null),
        );
    }
    obj.insert(
        "total_spend".into(),
        serde_json::to_value(&report.financials.total_spend).unwrap_or(Value::Null),
    );
}

fn openrouter_reconciliation_value(
    report: &OpenRouterReconciliationReport,
    currency_filter: Option<&str>,
    period: Option<&str>,
) -> Value {
    let mut value = serde_json::to_value(report).unwrap_or_else(|_| json!({}));
    openrouter_augment_reconciliation(&mut value, report);
    if let Some(obj) = value.as_object_mut() {
        if let Some(currency) = currency_filter {
            obj.insert("currency_filter".into(), json!(currency));
            if let Some(discrepancies) = obj.get_mut("discrepancies").and_then(Value::as_array_mut)
            {
                discrepancies.retain(|d| {
                    d.get("amount")
                        .and_then(|a| a.get("currency"))
                        .and_then(Value::as_str)
                        .is_some_and(|c| c.eq_ignore_ascii_case(currency))
                });
            }
        }
        if let Some(period) = period {
            obj.insert("period".into(), json!(period));
        }
    }
    value
}

fn cmd_or_reconcile(
    store: &SqliteUsageStore,
    from: Option<&str>,
    to: Option<&str>,
    currency: Option<&str>,
    period: Option<&str>,
    json: bool,
) -> UmrResult<i32> {
    let from_date = from
        .map(|v| normalize_timestamp("--from", v, false).map(|ts| ts[..10].to_string()))
        .transpose()?;
    let to_date = to
        .map(|v| normalize_timestamp("--to", v, true).map(|ts| ts[..10].to_string()))
        .transpose()?;
    let currency_filter = match currency {
        None => None,
        Some(raw) => {
            let normalized = normalize_currency_key(Some(raw));
            if normalized != UNSPECIFIED_CURRENCY && !is_valid_currency(&normalized) {
                return Err(Error::validation(
                    "--currency must be a 3-letter ISO-4217 code",
                ));
            }
            Some(normalized)
        }
    };
    let period = period
        .map(|p| {
            let p = p.trim().to_ascii_lowercase();
            if matches!(
                p.as_str(),
                "daily" | "day" | "weekly" | "week" | "monthly" | "month" | "range" | "all"
            ) {
                Ok(p)
            } else {
                Err(Error::validation(
                    "--period must be one of daily, weekly, monthly, all",
                ))
            }
        })
        .transpose()?;
    let request = ReconciliationRequest::for_range(from_date.as_deref(), to_date.as_deref());
    let now = now_rfc3339_utc();
    let report = OpenRouterReconciliation::new(store)
        .reconcile(&request, &now)
        .map_err(or_service_err)?;
    let value =
        openrouter_reconciliation_value(&report, currency_filter.as_deref(), period.as_deref());
    let human = render_or_reconcile_human(&report);
    or_emit(json, "usage openrouter reconcile", value, human)?;
    Ok(0)
}

// ---------------------------------------------------------------------------
// OpenRouter human renderers
// ---------------------------------------------------------------------------

fn or_text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => "—".to_string(),
    }
}

fn or_nanos(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_i64)
        .map(format_amount_nanos)
        .unwrap_or_else(|| "—".to_string())
}

fn render_or_status_human(value: &Value) -> String {
    let mut lines = Vec::new();
    let configured = value["configured"].as_bool().unwrap_or(false);
    lines.push(format!(
        "OpenRouter: {}",
        if configured {
            "configured"
        } else {
            "not configured"
        }
    ));
    if !configured {
        if let Some(note) = value["note"].as_str() {
            lines.push(note.to_string());
        }
        return lines.join("\n");
    }
    lines.push(format!("SecretRef: {}", or_text(value, "secret_ref")));
    lines.push(format!("Kind: {}", or_text(value, "auth_kind")));
    lines.push(format!("Status: {}", or_text(value, "status")));
    lines.push(format!("Auth status: {}", or_text(value, "auth_status")));
    lines.push(format!("Last checked: {}", or_text(value, "last_checked")));
    lines.push(format!("Rotated at: {}", or_text(value, "rotated_at")));
    lines.push(format!("Revoked at: {}", or_text(value, "revoked_at")));
    lines.push(format!("Last error: {}", or_text(value, "last_error")));
    if let Some(note) = value["note"].as_str() {
        lines.push(note.to_string());
    }
    lines.join("\n")
}

fn render_or_sync_activity_human(value: &Value) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "OpenRouter activity sync: status={} range={}..{} imported={} updated={} duplicates={} rejected={}",
        or_text(value, "status"),
        or_text(&value["range"], "from"),
        or_text(&value["range"], "to"),
        or_text(value, "imported"),
        or_text(value, "updated"),
        or_text(value, "duplicates"),
        or_text(value, "rejected")
    ));
    lines.push(format!(
        "API window: {}..{}",
        or_text(value, "api_window_start"),
        or_text(value, "api_window_end")
    ));
    if let Some(outside) = value["outside_window"].as_array() {
        if !outside.is_empty() {
            let dates: Vec<String> = outside
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            lines.push(format!(
                "Outside API window (no history fabricated): {}",
                dates.join(", ")
            ));
        }
    }
    if let Some(gaps) = value["coverage_gaps"].as_array() {
        for gap in gaps.iter().filter_map(|v| v.as_str()) {
            lines.push(format!("Coverage gap: {gap}"));
        }
    }
    lines.push(
        "Provider aggregates only (is_aggregate=1); no request-level events were fabricated."
            .to_string(),
    );
    lines.join("\n")
}

fn render_or_generation_read_human(value: &Value) -> String {
    let g = &value["generation"];
    let mut lines = Vec::new();
    lines.push(format!(
        "OpenRouter generation {} (read-only lookup)",
        or_text(value, "generation_id")
    ));
    lines.push(format!("Model: {}", or_text(g, "model")));
    lines.push(format!("Provider: {}", or_text(g, "provider_name")));
    lines.push(format!("Created at: {}", or_text(g, "created_at")));
    lines.push(format!("Total cost: {}", or_text(g, "total_cost")));
    lines.push(format!("Usage: {}", or_text(g, "usage")));
    lines.push(format!("BYOK: {}", or_text(g, "is_byok")));
    lines.join("\n")
}

fn render_or_backfill_human(value: &Value) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "OpenRouter generation {}: outcome={} lookup_status={} created={} enriched={}",
        or_text(value, "generation_id"),
        or_text(value, "outcome"),
        or_text(value, "lookup_status"),
        or_text(value, "created_event"),
        or_text(value, "enriched_event")
    ));
    lines.push(format!("Event: {}", or_text(value, "event_id")));
    lines.push(format!("Model: {}", or_text(value, "resolved_model")));
    lines.push(format!(
        "Upstream provider: {}",
        or_text(value, "upstream_provider")
    ));
    if let Some(message) = value["message"].as_str() {
        lines.push(format!("Note: {message}"));
    }
    lines.join("\n")
}

fn render_or_credits_human(value: &Value) -> String {
    let mut lines = Vec::new();
    if value.get("snapshots").is_some() {
        let snapshots = value["snapshots"].as_array().cloned().unwrap_or_default();
        lines.push(format!("OpenRouter credits snapshots: {}", snapshots.len()));
        if let Some(latest) = value.get("latest").filter(|v| !v.is_null()) {
            lines.push(format!(
                "Latest balance: observed={} total_credits={} total_usage={} remaining={} currency={}",
                or_text(latest, "observed_at"),
                or_nanos(latest, "total_credits_nanos"),
                or_nanos(latest, "total_usage_nanos"),
                or_nanos(latest, "remaining_credit_nanos"),
                or_text(latest, "currency")
            ));
        } else {
            lines.push("Latest balance: —".to_string());
        }
    } else {
        let snapshot = value.get("snapshot").unwrap_or(value);
        lines.push(format!(
            "OpenRouter credits snapshot: inserted={} duplicate={} observed={} total_credits={} remaining={} currency={}",
            or_text(value, "inserted"),
            or_text(value, "duplicate"),
            or_text(snapshot, "observed_at"),
            or_nanos(snapshot, "total_credits_nanos"),
            or_nanos(snapshot, "remaining_credit_nanos"),
            or_text(snapshot, "currency")
        ));
    }
    if let Some(caveat) = value["lifetime_caveat"].as_str() {
        lines.push(format!("Note: {caveat}"));
    }
    lines.join("\n")
}

fn render_or_purchases_human(value: &Value) -> String {
    let rows = value["purchases"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return "No OpenRouter credit purchases recorded.".to_string();
    }
    let table_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|p| {
            vec![
                or_text(p, "purchased_at"),
                or_nanos(p, "credit_amount_nanos"),
                or_nanos(p, "platform_fee_nanos"),
                or_nanos(p, "total_charged_nanos"),
                or_text(p, "currency"),
                or_text(p, "source"),
                or_text(p, "notes"),
            ]
        })
        .collect();
    render_table(
        &[
            "Purchased at",
            "Credit amount",
            "Fee",
            "Total charged",
            "Currency",
            "Source",
            "Note",
        ],
        &table_rows,
    )
}

fn render_or_reconcile_human(report: &OpenRouterReconciliationReport) -> String {
    let mut lines = Vec::new();
    let from = report.range.from.as_deref().unwrap_or("—");
    let to = report.range.to.as_deref().unwrap_or("—");
    lines.push(format!(
        "OpenRouter reconciliation: from={} to={} balanced={} coverage_complete={}",
        from, to, report.balanced, report.coverage_complete
    ));
    lines.push(format!(
        "Total spend (credits consumed + BYOK actual): {}",
        money_totals_string(&report.financials.total_spend)
    ));
    lines.push(format!(
        "Credits consumed: {}",
        money_totals_string(&report.financials.credits_consumed)
    ));
    lines.push(format!(
        "BYOK actual: {}",
        money_totals_string(&report.financials.byok_actual)
    ));
    lines.push(format!(
        "Purchases (prepaid asset, not expense): {}",
        money_totals_string(&report.financials.purchases_credit_amounts)
    ));
    lines.push(format!(
        "Remaining credit balance (asset): {}",
        money_totals_string(&report.financials.remaining_credit_balance)
    ));
    lines.push(format!("Discrepancies: {}", report.discrepancies.len()));
    for d in &report.discrepancies {
        lines.push(format!(
            "  - {} [{}] {} {}: {}",
            serde_json::to_value(d.kind)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| format!("{:?}", d.kind)),
            d.section,
            d.amount.currency,
            format_amount_nanos(d.amount.nanos),
            d.evidence
        ));
    }
    for warning in &report.warnings {
        lines.push(format!("Warning: {warning}"));
    }
    lines.push(
        "Anti-double-count: credit purchases are prepaid asset/cash-flow records, never inference expense; total spend = credits consumed + BYOK actual per currency."
            .to_string(),
    );
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// JSON / human renderers
// ---------------------------------------------------------------------------

fn dimension_name(d: Dimension) -> &'static str {
    match d {
        Dimension::Overall => "overall",
        Dimension::Provider => "provider",
        Dimension::Model => "model",
        Dimension::Agent => "agent",
        Dimension::Project => "project",
        Dimension::AgentSubagent => "subagent",
        Dimension::Session => "session",
        Dimension::Task => "task",
    }
}

fn period_name(p: Period) -> &'static str {
    match p {
        Period::Daily => "daily",
        Period::Weekly => "weekly",
        Period::Monthly => "monthly",
    }
}

fn format_amount_major(value: f64) -> String {
    let abs = value.abs();
    if abs == 0.0 {
        "0.00".to_string()
    } else if abs < 0.0001 {
        format!("{value:.6}")
    } else if abs < 1.0 {
        format!("{value:.4}")
    } else {
        format!("{value:.2}")
    }
}

fn format_amount_nanos(nanos: i64) -> String {
    format_amount_major(nanos as f64 / 1_000_000_000.0)
}

fn money_totals_string(totals: &CurrencyTotals) -> String {
    if totals.is_empty() {
        return "—".to_string();
    }
    totals
        .by_currency
        .values()
        .map(|amount| format!("{} {}", amount.currency, format_amount_nanos(amount.nanos)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn ratio_string(value: Option<f64>) -> String {
    value
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "—".to_string())
}

fn cache_hit_string(value: Option<f64>) -> String {
    value
        .map(|v| format!("{:.1}%", v * 100.0))
        .unwrap_or_else(|| "—".to_string())
}

fn outcomes_string(outcomes: &OutcomeSummary) -> String {
    if !outcomes.has_any() {
        return "—".to_string();
    }
    format!(
        "{} completed / {} failed",
        outcomes.task_completed, outcomes.test_failed
    )
}

fn inferred_money_string(value: Option<f64>, currency: Option<&str>) -> String {
    match value {
        Some(v) => match currency {
            Some(c) => format!("~ {} {}", format_amount_major(v), c),
            None => format!("~ {}", format_amount_major(v)),
        },
        None => "—".to_string(),
    }
}

fn inferred_number_string(value: Option<f64>) -> String {
    value
        .map(|v| format!("~ {v:.2}"))
        .unwrap_or_else(|| "—".to_string())
}

fn inferred_facts_columns(facts: &UsageFacts, inferred: &InferredMetrics) -> Vec<String> {
    vec![
        outcomes_string(&facts.outcomes),
        inferred_money_string(
            inferred.cost_per_completed_task,
            inferred.cost_per_completed_task_currency.as_deref(),
        ),
        inferred_number_string(inferred.requests_per_completed_task),
    ]
}

fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
    }
    let format_row = |cells: &[String]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let width = widths.get(i).copied().unwrap_or(0);
                let pad = width.saturating_sub(cell.chars().count());
                format!("{cell}{}", " ".repeat(pad))
            })
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    let header_cells: Vec<String> = headers.iter().map(|h| (*h).to_string()).collect();
    let mut out = String::new();
    out.push_str(&format_row(&header_cells));
    out.push('\n');
    let separator: Vec<String> = widths.iter().map(|w| "-".repeat((*w).max(1))).collect();
    out.push_str(&format_row(&separator));
    out.push('\n');
    for row in rows {
        out.push_str(&format_row(row));
        out.push('\n');
    }
    out
}

fn render_report_human(
    report: &AggregationReport,
    range: &DateRange,
    currency: Option<&str>,
) -> String {
    let mut out = format!(
        "Usage report: dimension={} period={} from={} to={} currency={}\n",
        dimension_name(report.dimension),
        period_name(report.period),
        range.from.as_deref().unwrap_or("any"),
        range.to.as_deref().unwrap_or("any"),
        currency.unwrap_or("all")
    );
    let headers = [
        "Group",
        "Requests",
        "Tokens (in/out)",
        "I/O ratio",
        "Cache hit",
        "Actual spend",
        "Estimated list",
        "Fixed charges",
        "Outcomes",
        "Cost/task (inferred)",
        "Requests/task (inferred)",
    ];
    let row_for = |label: &str, facts: &UsageFacts, inferred: &InferredMetrics| -> Vec<String> {
        let mut row = vec![
            label.to_string(),
            facts.request_count.to_string(),
            format!("{} / {}", facts.input_tokens, facts.output_tokens),
            ratio_string(facts.input_output_ratio),
            cache_hit_string(facts.cache_hit_rate),
            money_totals_string(&facts.actual_spend),
            money_totals_string(&facts.estimated_list),
            money_totals_string(&facts.fixed_charges),
        ];
        row.extend(inferred_facts_columns(facts, inferred));
        row
    };
    let mut rows: Vec<Vec<String>> = report
        .groups
        .iter()
        .map(|group| {
            let label = match (&group.key, group.dimension) {
                (Some(key), _) => key.clone(),
                (None, Dimension::Overall) => "overall".to_string(),
                (None, _) => "unspecified".to_string(),
            };
            row_for(&label, &group.facts, &group.inferred)
        })
        .collect();
    rows.push(row_for(
        "TOTAL",
        &report.totals.facts,
        &report.totals.inferred,
    ));
    out.push_str(&render_table(&headers, &rows));
    out.push_str(
        "Note: facts are measured; metrics marked ~ are inferred and blank as — when outcomes/spend are absent.\n",
    );
    out
}

fn render_summary_human(
    summary: &UsageSummary,
    range: &DateRange,
    currency: Option<&str>,
) -> String {
    let facts = &summary.facts;
    let inferred = &summary.inferred;
    let mut out = String::new();
    out.push_str(&format!(
        "Usage summary: from={} to={} currency={}\n",
        range.from.as_deref().unwrap_or("any"),
        range.to.as_deref().unwrap_or("any"),
        currency.unwrap_or("all")
    ));
    out.push_str(&format!(
        "  Events: {}  Requests: {}\n",
        facts.event_count, facts.request_count
    ));
    out.push_str(&format!(
        "  Tokens: total {} (input {}, output {}, cache read {}, reasoning {})\n",
        facts.total_tokens,
        facts.input_tokens,
        facts.output_tokens,
        facts.cache_read_tokens,
        facts.reasoning_tokens
    ));
    out.push_str(&format!(
        "  Input/output ratio: {}  Cache hit rate: {}\n",
        ratio_string(facts.input_output_ratio),
        cache_hit_string(facts.cache_hit_rate)
    ));
    out.push_str(&format!(
        "  Actual spend (measured): {}  Estimated list (not spend): {}  Fixed charges: {}\n",
        money_totals_string(&facts.actual_spend),
        money_totals_string(&facts.estimated_list),
        money_totals_string(&facts.fixed_charges)
    ));
    out.push_str(&format!(
        "  Combined spend (actual + fixed, per currency): {}\n",
        money_totals_string(&summary.currency_totals)
    ));
    out.push_str(&format!(
        "  Outcomes (measured): {}\n",
        outcomes_string(&facts.outcomes)
    ));
    out.push_str(&format!(
        "  Inferred cost/task: {}  requests/task: {} (method {}, confidence {})\n",
        inferred_money_string(
            inferred.cost_per_completed_task,
            inferred.cost_per_completed_task_currency.as_deref()
        ),
        inferred_number_string(inferred.requests_per_completed_task),
        inferred.method,
        inferred.confidence
    ));
    if let Some(reason) = &inferred.reason {
        out.push_str(&format!("  Inferred reason: {reason}\n"));
    }
    out
}

fn render_allowances_human(latest: &[AllowanceSnapshot], fixed: &[FixedCharge]) -> String {
    let mut out = String::new();
    if latest.is_empty() {
        out.push_str("No allowance snapshots recorded yet.\n");
    } else {
        out.push_str("Latest allowance snapshots\n");
        let rows: Vec<Vec<String>> = latest
            .iter()
            .map(|s| {
                vec![
                    s.provider_id.clone(),
                    s.window.as_str().to_string(),
                    format!("{:.1}%", s.percent_consumed),
                    s.status.clone().unwrap_or_else(|| "—".to_string()),
                    s.resets_at.clone().unwrap_or_else(|| "—".to_string()),
                    s.observed_at.clone(),
                ]
            })
            .collect();
        out.push_str(&render_table(
            &[
                "Provider", "Window", "Consumed", "Status", "Resets", "Observed",
            ],
            &rows,
        ));
    }
    out.push('\n');
    if fixed.is_empty() {
        out.push_str("No fixed charges recorded yet.\n");
    } else {
        out.push_str("Subscription fixed charges\n");
        let rows: Vec<Vec<String>> = fixed
            .iter()
            .map(|c| {
                let period = match (&c.period_start, &c.period_end) {
                    (Some(start), Some(end)) => format!("{start} .. {end}"),
                    _ => c.recorded_at.clone(),
                };
                vec![
                    c.provider_id.clone(),
                    period,
                    serde_json::to_value(c.charge_kind)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_else(|| format!("{:?}", c.charge_kind)),
                    format!("{} {}", c.currency, format_amount_nanos(c.amount_nanos)),
                    c.source.clone().unwrap_or_else(|| "—".to_string()),
                ]
            })
            .collect();
        out.push_str(&render_table(
            &["Provider", "Period", "Kind", "Amount", "Source"],
            &rows,
        ));
    }
    out
}

fn is_go_provider(provider_id: &str) -> bool {
    let id = provider_id.trim().to_ascii_lowercase();
    id == "go"
        || id.starts_with("opencode")
        || id.contains("opencode-go")
        || id.ends_with("-go")
        || id.ends_with("_go")
}

fn comparison_value(report: &ComparisonReport) -> UmrResult<Value> {
    let mut value = serde_json::to_value(report)
        .map_err(|e| Error::operational(format!("failed to serialize comparison: {e}")))?;
    let combined_requests = report
        .openrouter
        .request_count
        .saturating_add(report.opencode_go.request_count);
    let warning = if report.warnings.is_empty() {
        Value::Null
    } else {
        json!(report.warnings.join("; "))
    };
    if let Some(obj) = value.as_object_mut() {
        if let Some(go) = obj.get_mut("opencode_go").and_then(Value::as_object_mut) {
            go.insert("requests".into(), json!(report.opencode_go.request_count));
            go.insert(
                "equivalent_list_value".into(),
                serde_json::to_value(&report.opencode_go.estimated_list_value)
                    .unwrap_or(Value::Null),
            );
            if let Some(snap) = report
                .latest_allowance_snapshots
                .iter()
                .filter(|s| is_go_provider(&s.provider_id))
                .max_by(|a, b| a.observed_at.cmp(&b.observed_at))
            {
                go.insert("allowance_percent".into(), json!(snap.percent_consumed));
                go.insert("allowance_window".into(), json!(snap.window.as_str()));
                go.insert("allowance_resets_at".into(), json!(snap.resets_at));
                go.insert("allowance_status".into(), json!(snap.status));
            }
        }
        if let Some(or) = obj.get_mut("openrouter").and_then(Value::as_object_mut) {
            or.insert("requests".into(), json!(report.openrouter.request_count));
        }
        obj.insert(
            "combined".into(),
            json!({
                "requests": combined_requests,
                "event_count": report.openrouter.event_count + report.opencode_go.event_count,
                "actual_spend": serde_json::to_value(&report.openrouter.actual_spend).unwrap_or(Value::Null),
                "fixed_charges": serde_json::to_value(&report.opencode_go.fixed_charges).unwrap_or(Value::Null),
                "total_spend": serde_json::to_value(&report.total_spend).unwrap_or(Value::Null),
            }),
        );
        obj.insert("warning".into(), warning.clone());
        obj.insert("mixed_usage_warning".into(), warning);
        obj.insert(
            "no_double_count_note".into(),
            json!("Each request belongs to exactly one billing side (Go allowance or OpenRouter PAYG); combined total spend = actual PAYG spend + Go fixed charges per currency; estimates and allowance-equivalent list values are excluded."),
        );
    }
    Ok(value)
}

fn render_compare_human(
    report: &ComparisonReport,
    period: Period,
    range: &DateRange,
    currency: Option<&str>,
) -> String {
    let mut out = format!(
        "Usage comparison (OpenCode Go vs OpenRouter): period={} from={} to={} currency={}\n",
        period_name(period),
        range.from.as_deref().unwrap_or("any"),
        range.to.as_deref().unwrap_or("any"),
        currency.unwrap_or("all")
    );
    let go = &report.opencode_go;
    let or = &report.openrouter;
    let go_snapshot = report
        .latest_allowance_snapshots
        .iter()
        .filter(|s| is_go_provider(&s.provider_id))
        .max_by(|a, b| a.observed_at.cmp(&b.observed_at));
    let go_allowance = go_snapshot
        .map(|s| format!("{:.1}% ({})", s.percent_consumed, s.window.as_str()))
        .unwrap_or_else(|| "—".to_string());
    let combined_requests = or.request_count.saturating_add(go.request_count);
    let rows = vec![
        vec![
            "Requests".to_string(),
            go.request_count.to_string(),
            or.request_count.to_string(),
            combined_requests.to_string(),
        ],
        vec![
            "Allowance consumed".to_string(),
            go_allowance,
            "—".to_string(),
            "—".to_string(),
        ],
        vec![
            "Equivalent list value (inferred)".to_string(),
            money_totals_string(&go.estimated_list_value),
            "—".to_string(),
            "—".to_string(),
        ],
        vec![
            "Fixed charge".to_string(),
            money_totals_string(&go.fixed_charges),
            "—".to_string(),
            money_totals_string(&go.fixed_charges),
        ],
        vec![
            "Actual spend".to_string(),
            "—".to_string(),
            money_totals_string(&or.actual_spend),
            money_totals_string(&or.actual_spend),
        ],
        vec![
            "Total spend (actual + fixed; estimates excluded)".to_string(),
            "—".to_string(),
            "—".to_string(),
            money_totals_string(&report.total_spend),
        ],
    ];
    out.push_str(&render_table(
        &[
            "Metric",
            "OpenCode Go (subscription)",
            "OpenRouter (PAYG)",
            "Combined",
        ],
        &rows,
    ));
    out.push_str(&format!(
        "Effective Go saving (inferred): {} (method {}, confidence {})\n",
        inferred_money_string(
            report.effective_saving.opencode_go_effective_saving,
            report
                .effective_saving
                .opencode_go_effective_saving_currency
                .as_deref()
        ),
        report.effective_saving.method,
        report.effective_saving.confidence
    ));
    if !report.comparable {
        out.push_str("Currency comparability: false (currencies are never mixed)\n");
    }
    for warning in &report.warnings {
        out.push_str(&format!("Warning: {warning}\n"));
    }
    out.push_str(
        "No double count: each request belongs to exactly one billing side (Go allowance or OpenRouter PAYG); combined total spend = actual PAYG spend + Go fixed charges per currency; estimates and allowance-equivalent list values are excluded.\n",
    );
    out
}

fn render_integrations_human(records: &[umr_usage::compat::CompatibilityRecord]) -> String {
    let rows: Vec<Vec<String>> = records
        .iter()
        .map(|r| {
            let methods = r
                .integration_methods
                .iter()
                .map(|m| {
                    serde_json::to_value(m)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_else(|| format!("{m:?}"))
                })
                .collect::<Vec<_>>()
                .join(", ");
            vec![
                r.agent_id.clone(),
                r.vendor.clone().unwrap_or_else(|| "—".to_string()),
                serde_json::to_value(r.integration_status)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| format!("{:?}", r.integration_status)),
                methods,
                r.operating_systems.join(", "),
                r.last_verified.clone().unwrap_or_else(|| "—".to_string()),
            ]
        })
        .collect();
    render_table(
        &[
            "Agent",
            "Vendor",
            "Status",
            "Methods",
            "OS",
            "Last verified",
        ],
        &rows,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::fs;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};
    use umr_core::registry::Registry;
    use umr_usage::event::{
        AllowanceWindow, ChargeKind, CostConfidence, IntegrationEvent, OutcomeKind, UsageEvent,
    };
    use umr_usage::ingest::prepare_fixed_charge;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "umr-cli-usage6-{label}-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn temp_store(label: &str) -> (TempDir, SqliteUsageStore) {
        let dir = TempDir::new(label);
        let db = dir.path.join("operations.sqlite");
        let store = SqliteUsageStore::open(&db).expect("open temp usage db");
        (dir, store)
    }

    fn payg_usage() -> UsageEvent {
        UsageEvent {
            id: "usd-payg".into(),
            occurred_at: "2026-12-20T10:00:00Z".into(),
            source: "gateway".into(),
            adapter_id: "openrouter".into(),
            provider_id: Some("openrouter".into()),
            model_id: Some("glm-5".into()),
            agent_id: Some("pi".into()),
            project_id: Some("proj-a".into()),
            session_id: Some("sess-mixed".into()),
            task_id: Some("task-1".into()),
            input_tokens: Some(300),
            output_tokens: Some(100),
            cache_read_tokens: Some(100),
            request_count: 1,
            billing_source: umr_usage::event::BillingSource::PayAsYouGo,
            currency: Some("USD".into()),
            actual_cost_nanos: Some(1_200_000),
            estimated_cost_nanos: Some(5_000),
            ..UsageEvent::default()
        }
    }

    fn go_usage() -> UsageEvent {
        UsageEvent {
            id: "eur-go".into(),
            occurred_at: "2026-12-21T11:00:00Z".into(),
            source: "agent".into(),
            adapter_id: "opencode".into(),
            provider_id: Some("opencode-go".into()),
            model_id: Some("glm-5".into()),
            agent_id: Some("opencode".into()),
            project_id: Some("proj-a".into()),
            session_id: Some("sess-mixed".into()),
            task_id: Some("task-2".into()),
            input_tokens: Some(200),
            output_tokens: Some(50),
            request_count: 1,
            billing_source: umr_usage::event::BillingSource::SubscriptionAllowance,
            currency: Some("EUR".into()),
            estimated_cost_nanos: Some(700_000_000),
            allowance_consumption: Some(json!({"tokens": 10})),
            ..UsageEvent::default()
        }
    }

    fn seed_ledger(store: &dyn UsageStore) {
        let report = store
            .ingest(vec![
                IntegrationEvent::from_usage("openrouter", "1", payg_usage()),
                IntegrationEvent::from_usage("opencode", "1", go_usage()),
            ])
            .expect("ingest events");
        assert_eq!(report.inserted, 2);

        let inserted = store
            .record_outcome(OutcomeRecord {
                id: String::new(),
                idempotency_key: Some("outcome-1".into()),
                task_id: Some("task-1".into()),
                session_id: Some("sess-mixed".into()),
                project_id: Some("proj-a".into()),
                outcome_kind: OutcomeKind::TaskCompleted,
                observed_at: "2026-12-20T12:00:00Z".into(),
                source: "manual".into(),
                evidence_ref: None,
                is_inferred: false,
                confidence: Some(CostConfidence::High),
                metadata_json: None,
            })
            .expect("record outcome");
        assert!(inserted);

        let (_key, charge) = prepare_fixed_charge(FixedCharge {
            id: String::new(),
            idempotency_key: Some("go-fixed-2026-12".into()),
            provider_id: "opencode-go".into(),
            period_start: Some("2026-12-01T00:00:00Z".into()),
            period_end: Some("2027-01-01T00:00:00Z".into()),
            amount_nanos: 10_000_000_000_i64,
            currency: "USD".into(),
            charge_kind: ChargeKind::SubscriptionFixed,
            source: Some("manual".into()),
            recorded_at: "2026-12-01T00:00:00Z".into(),
            notes: None,
            raw_source_json: None,
        })
        .expect("prepare fixed charge");
        assert!(store.insert_fixed_charge(charge).expect("insert charge"));

        let inserted = store
            .insert_allowance_snapshots(vec![AllowanceSnapshot {
                id: String::new(),
                idempotency_key: Some("snap-1".into()),
                provider_id: "opencode-go".into(),
                window: AllowanceWindow::Rolling5h,
                percent_consumed: 42.5,
                resets_at: Some("2026-12-20T15:00:00Z".into()),
                status: Some("ok".into()),
                rate_limit_status: Some("normal".into()),
                observed_at: "2026-12-20T10:00:00Z".into(),
                adapter_id: "opencode-go".into(),
                raw_source_json: None,
            }])
            .expect("insert snapshot");
        assert_eq!(inserted, 1);
    }

    #[test]
    fn cli_parses_usage_subcommands_and_flags() {
        let cli = crate::Cli::try_parse_from([
            "umr",
            "--json",
            "usage",
            "--usage-db",
            "/tmp/usage.sqlite",
            "report",
            "--dimension",
            "provider",
            "--period",
            "weekly",
            "--from",
            "2026-12-01",
            "--to",
            "2026-12-31",
            "--currency",
            "usd",
        ])
        .expect("parse usage report");
        assert!(cli.json);
        match cli.command {
            crate::Command::Usage { usage_db, cmd } => {
                assert_eq!(usage_db.as_deref(), Some(Path::new("/tmp/usage.sqlite")));
                match cmd {
                    UsageCommand::Report {
                        dimension,
                        period,
                        from,
                        to,
                        currency,
                        convert,
                        fx_rates,
                    } => {
                        assert_eq!(dimension, "provider");
                        assert_eq!(period, "weekly");
                        assert_eq!(from.as_deref(), Some("2026-12-01"));
                        assert_eq!(to.as_deref(), Some("2026-12-31"));
                        assert_eq!(currency.as_deref(), Some("usd"));
                        assert!(convert.is_none());
                        assert!(fx_rates.is_none());
                    }
                    other => panic!("unexpected cmd: {other:?}"),
                }
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = crate::Cli::try_parse_from(["umr", "usage", "prune"]).expect("parse prune");
        match cli.command {
            crate::Command::Usage {
                cmd: UsageCommand::Prune { yes },
                ..
            } => assert!(!yes),
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = crate::Cli::try_parse_from(["umr", "usage", "prune", "--confirm"])
            .expect("parse prune confirm");
        match cli.command {
            crate::Command::Usage {
                cmd: UsageCommand::Prune { yes },
                ..
            } => assert!(yes),
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = crate::Cli::try_parse_from(["umr", "usage", "compare", "--period", "monthly"])
            .expect("parse compare");
        match cli.command {
            crate::Command::Usage {
                cmd: UsageCommand::Compare { period, .. },
                ..
            } => assert_eq!(period, "monthly"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn report_and_summary_json_envelope_and_human_tables() {
        let (_dir, store) = temp_store("report");
        seed_ledger(&store);

        let report = build_report(
            &store,
            Dimension::Provider,
            Period::Daily,
            &DateRange::default(),
            None,
        )
        .expect("build report");
        assert_eq!(report.groups.len(), 2);
        assert_eq!(report.totals.facts.event_count, 2);
        assert_eq!(report.totals.facts.total_tokens, 650);
        let value = serde_json::to_value(&report).expect("serialize report");
        let envelope = crate::json_envelope("usage report", value);
        assert_eq!(envelope["schema"], 1);
        assert_eq!(envelope["command"], "usage report");
        assert_eq!(envelope["data"]["dimension"], "provider");
        assert_eq!(envelope["data"]["groups"].as_array().unwrap().len(), 2);

        let json_render = serde_json::to_string(&envelope).unwrap();
        assert!(!json_render.contains("NaN"));

        // Overall report with outcome + USD spend yields labelled ~ inferred values.
        let overall = build_report(
            &store,
            Dimension::Overall,
            Period::Daily,
            &DateRange::default(),
            None,
        )
        .expect("build overall report");
        let human = render_report_human(&overall, &DateRange::default(), None);
        assert!(human.contains("Group"));
        assert!(human.contains("TOTAL"));
        assert!(human.contains("~ 10.00 USD"), "human: {human}");
        assert!(human.contains("~ 2.00"), "human: {human}");

        // Currency filter narrows to USD only.
        let usd = build_report(
            &store,
            Dimension::Provider,
            Period::Daily,
            &DateRange::default(),
            Some("USD"),
        )
        .expect("build usd report");
        assert_eq!(usd.groups.len(), 1);
        assert_eq!(usd.groups[0].key.as_deref(), Some("openrouter"));

        let summary = build_summary(&store, &DateRange::default(), None).expect("summary");
        assert_eq!(summary.facts.request_count, 2);
        let cpt = summary.inferred.cost_per_completed_task.unwrap();
        assert!((cpt - 10.0012).abs() < 1e-6);
        assert_eq!(
            summary.inferred.cost_per_completed_task_currency.as_deref(),
            Some("USD")
        );
        let summary_value = serde_json::to_value(&summary).expect("serialize summary");
        let envelope = crate::json_envelope("usage summary", summary_value);
        assert_eq!(envelope["schema"], 1);
        assert_eq!(envelope["command"], "usage summary");
        assert_eq!(envelope["data"]["facts"]["outcomes"]["task_completed"], 1);
        let human = render_summary_human(&summary, &DateRange::default(), None);
        assert!(human.contains("Actual spend (measured): USD 0.0012"));
        assert!(human.contains("Inferred cost/task: ~ 10.00 USD"));
    }

    #[test]
    fn empty_ledger_missing_data_stays_null_and_dash() {
        let (_dir, store) = temp_store("empty");
        let summary = build_summary(&store, &DateRange::default(), None).expect("summary");
        assert_eq!(summary.facts.event_count, 0);
        assert!(summary.inferred.cost_per_completed_task.is_none());
        assert!(summary.inferred.reason.is_some());
        let value = serde_json::to_value(&summary).unwrap();
        assert!(value["inferred"]["cost_per_completed_task"].is_null());
        assert!(value["facts"]["input_output_ratio"].is_null());
        let human = render_summary_human(&summary, &DateRange::default(), None);
        assert!(human.contains("—"));
        assert!(!human.contains("~ 0.00"));

        let report = build_report(
            &store,
            Dimension::Overall,
            Period::Daily,
            &DateRange::default(),
            None,
        )
        .expect("report");
        assert!(report.groups.is_empty());
        let human = render_report_human(&report, &DateRange::default(), None);
        assert!(human.contains("TOTAL"));
        assert!(human.contains("—"));
    }

    #[test]
    fn compare_reports_no_double_count_fixed_charge_and_currency_warnings() {
        let (_dir, store) = temp_store("compare");
        seed_ledger(&store);

        let report = build_compare(&store, &DateRange::default(), None).expect("compare");
        assert_eq!(report.openrouter.request_count, 1);
        assert_eq!(report.opencode_go.request_count, 1);
        assert!(!report.comparable);
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("incomparable currencies")));
        assert_eq!(
            report.total_spend.by_currency["USD"].nanos,
            10_001_200_000_i64
        );
        assert!(!report.total_spend.by_currency.contains_key("EUR"));
        assert_eq!(
            report.opencode_go.estimated_list_value.by_currency["EUR"].nanos,
            700_000_000
        );
        assert_eq!(
            report.opencode_go.fixed_charges.by_currency["USD"].nanos,
            10_000_000_000_i64
        );
        assert_eq!(report.fixed_charges_by_period.len(), 1);

        let value = comparison_value(&report).expect("comparison json");
        assert_eq!(value["combined"]["requests"], 2);
        assert_eq!(
            value["combined"]["total_spend"]["by_currency"]["USD"]["nanos"],
            10_001_200_000_i64
        );
        assert_eq!(value["opencode_go"]["allowance_percent"], 42.5);
        assert!(value["no_double_count_note"].is_string());
        let envelope = crate::json_envelope("usage compare", value);
        assert_eq!(envelope["schema"], 1);
        assert_eq!(envelope["command"], "usage compare");

        let human = render_compare_human(&report, Period::Daily, &DateRange::default(), None);
        assert!(human.contains("No double count"));
        assert!(human.contains("USD 10.00"));
        assert!(human.contains("EUR 0.70"));
        assert!(human.contains("42.5% (rolling_5h)"));
    }

    #[test]
    fn allowances_integrations_and_validation_helpers() {
        let (_dir, store) = temp_store("allowances");
        seed_ledger(&store);

        let latest = latest_snapshots(&store).expect("latest");
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].percent_consumed, 42.5);
        let fixed = store.list_fixed_charges(None, 1000).unwrap();
        assert_eq!(fixed.len(), 1);
        let human = render_allowances_human(&latest, &fixed);
        assert!(human.contains("opencode-go"));
        assert!(human.contains("rolling_5h"));
        assert!(human.contains("42.5%"));
        assert!(human.contains("USD 10.00"));

        let mut registry = default_compatibility_registry();
        for rec in store.list_compatibility().unwrap() {
            registry.insert(rec);
        }
        let records: Vec<_> = registry.list().into_iter().cloned().collect();
        assert!(records.len() >= 6);
        let human = render_integrations_human(&records);
        assert!(human.contains("opencode"));
        assert!(human.contains("Agent"));

        assert!(parse_dimension("provider").is_ok());
        assert!(parse_dimension("subagent").is_ok());
        assert!(parse_dimension("bogus").is_err());
        assert!(parse_period("weekly").is_ok());
        assert!(parse_period("hourly").is_err());
        assert!(parse_currency_filter(Some("usd")).unwrap().as_deref() == Some("USD"));
        assert!(parse_currency_filter(Some("us")).is_err());
        assert!(build_range(Some("2026-12-20"), Some("2026-12-01")).is_err());
        assert!(build_range(Some("bad"), None).is_err());
        assert_eq!(
            build_range(Some("2026-12-20"), Some("2026-12-20"))
                .unwrap()
                .to
                .as_deref(),
            Some("2026-12-20T23:59:59Z")
        );
    }

    #[test]
    fn prune_refuses_without_confirmation_and_honors_settings_retention() {
        let (_dir, store) = temp_store("prune");
        let mut old = payg_usage();
        old.id = "old".into();
        old.occurred_at = "2000-01-01T00:00:00Z".into();
        let mut new = payg_usage();
        new.id = "new".into();
        new.occurred_at = "2999-01-01T00:00:00Z".into();
        store
            .ingest(vec![
                IntegrationEvent::from_usage("openrouter", "1", old),
                IntegrationEvent::from_usage("openrouter", "1", new),
            ])
            .expect("ingest");
        store
            .insert_allowance_snapshots(vec![
                AllowanceSnapshot {
                    id: String::new(),
                    idempotency_key: Some("old-snap".into()),
                    provider_id: "opencode-go".into(),
                    window: AllowanceWindow::Monthly,
                    percent_consumed: 1.0,
                    resets_at: None,
                    status: None,
                    rate_limit_status: None,
                    observed_at: "2000-01-01T00:00:00Z".into(),
                    adapter_id: "opencode-go".into(),
                    raw_source_json: None,
                },
                AllowanceSnapshot {
                    id: String::new(),
                    idempotency_key: Some("new-snap".into()),
                    provider_id: "opencode-go".into(),
                    window: AllowanceWindow::Monthly,
                    percent_consumed: 2.0,
                    resets_at: None,
                    status: None,
                    rate_limit_status: None,
                    observed_at: "2999-01-01T00:00:00Z".into(),
                    adapter_id: "opencode-go".into(),
                    raw_source_json: None,
                },
            ])
            .expect("insert snapshots");

        let mut reg = Registry::new();
        reg.settings.usage.retention_days = Some(30);
        reg.settings.usage.snapshot_retention_days = Some(365);

        // Declined prompt -> exit 1, nothing deleted.
        let mut declined: &[u8] = b"n\n";
        let outcome = run_usage_prune(&store, &reg, false, &mut declined).expect("prune declined");
        assert_eq!(outcome.code, 1);
        assert!(outcome.aborted);
        assert_eq!(outcome.report.total_pruned(), 0);
        assert_eq!(store.query_events(&UsageQuery::default()).unwrap().len(), 2);
        assert_eq!(
            store
                .list_allowance_snapshots(None, None, 10)
                .unwrap()
                .len(),
            2
        );

        // Interactive y -> prunes aged rows per settings.
        let mut approved: &[u8] = b"y\n";
        let outcome = run_usage_prune(&store, &reg, false, &mut approved).expect("prune approved");
        assert_eq!(outcome.code, 0);
        assert!(!outcome.aborted);
        assert_eq!(outcome.report.events_pruned, 1);
        assert_eq!(outcome.report.snapshots_pruned, 1);
        let remaining = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, "new");
        let snapshots = store.list_allowance_snapshots(None, None, 10).unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].observed_at, "2999-01-01T00:00:00Z");

        // --yes bypasses the prompt (no reader input needed).
        let mut old2 = payg_usage();
        old2.id = "old2".into();
        old2.occurred_at = "2000-06-01T00:00:00Z".into();
        store
            .ingest(vec![IntegrationEvent::from_usage("openrouter", "1", old2)])
            .expect("ingest old2");
        let mut empty = Cursor::new(Vec::<u8>::new());
        let outcome = run_usage_prune(&store, &reg, true, &mut empty).expect("prune yes");
        assert_eq!(outcome.code, 0);
        assert_eq!(outcome.report.events_pruned, 1);

        // No retention windows configured -> skipped, nothing pruned, exit 0.
        let mut no_retention = Registry::new();
        no_retention.settings.usage.retention_days = None;
        no_retention.settings.usage.snapshot_retention_days = None;
        let mut empty = Cursor::new(Vec::<u8>::new());
        let outcome =
            run_usage_prune(&store, &no_retention, false, &mut empty).expect("prune skipped");
        assert_eq!(outcome.code, 0);
        assert!(outcome.skipped);
        assert_eq!(outcome.report.total_pruned(), 0);
    }

    fn usage_fixture_text(name: &str) -> String {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../umr-adapters/tests/fixtures/usage")
            .join(name);
        fs::read_to_string(&source).expect("read usage fixture")
    }

    fn stage_file(home: &Path, relative: &str, content: &str) {
        let path = home.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent");
        }
        fs::write(path, content).expect("write fixture");
    }

    fn stage_pi_main(home: &Path) {
        stage_file(
            home,
            ".pi/agent/sessions/--home-dev-demo-project--/2026-12-20T09-00-00-000Z_11111111-1111-4111-8111-111111111111.jsonl",
            &usage_fixture_text("pi_v3_main.jsonl"),
        );
    }

    fn ingest_request(adapter: &str, home: &Path, dry_run: bool) -> IngestRequest {
        IngestRequest {
            adapter: adapter.to_string(),
            path: None,
            home: Some(home.to_path_buf()),
            since: None,
            limit: None,
            dry_run,
        }
    }

    #[test]
    fn cli_parses_usage_ingest_and_adapters_subcommands() {
        let cli = crate::Cli::try_parse_from([
            "umr",
            "usage",
            "ingest",
            "--adapter",
            "pi",
            "--path",
            "/tmp/pi.jsonl",
            "--home",
            "/tmp/home",
            "--since",
            "2026-12-01",
            "--limit",
            "10",
            "--dry-run",
            "--yes",
        ])
        .expect("parse usage ingest");
        match cli.command {
            crate::Command::Usage {
                cmd:
                    UsageCommand::Ingest {
                        adapter,
                        path,
                        home,
                        since,
                        limit,
                        dry_run,
                        yes,
                    },
                ..
            } => {
                assert_eq!(adapter, "pi");
                assert_eq!(path.as_deref(), Some(Path::new("/tmp/pi.jsonl")));
                assert_eq!(home.as_deref(), Some(Path::new("/tmp/home")));
                assert_eq!(since.as_deref(), Some("2026-12-01"));
                assert_eq!(limit, Some(10));
                assert!(dry_run);
                assert!(yes);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = crate::Cli::try_parse_from(["umr", "usage", "ingest"])
            .expect("parse usage ingest defaults");
        match cli.command {
            crate::Command::Usage {
                cmd:
                    UsageCommand::Ingest {
                        adapter,
                        path,
                        home,
                        since,
                        limit,
                        dry_run,
                        yes,
                    },
                ..
            } => {
                assert_eq!(adapter, "all");
                assert!(path.is_none());
                assert!(home.is_none());
                assert!(since.is_none());
                assert_eq!(limit, None);
                assert!(!dry_run);
                assert!(!yes);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli =
            crate::Cli::try_parse_from(["umr", "usage", "adapters"]).expect("parse usage adapters");
        assert!(matches!(
            cli.command,
            crate::Command::Usage {
                cmd: UsageCommand::Adapters {},
                ..
            }
        ));
    }

    #[test]
    fn ingest_dry_run_apply_dedupe_gates_and_json_envelope() {
        let (dir, store) = temp_store("ingest");
        let home = dir.path.join("home");
        fs::create_dir_all(&home).unwrap();
        stage_pi_main(&home);

        // Dry run works with opt-in disabled, parses counts, JSON envelope is schema 1.
        let default_reg = Registry::new();
        let mut empty = Cursor::new(Vec::<u8>::new());
        let outcome = run_usage_ingest(
            &store,
            &default_reg,
            &ingest_request("pi", &home, true),
            false,
            &mut empty,
        )
        .expect("dry run");
        assert_eq!(outcome.code, 0);
        assert!(!outcome.aborted);
        assert!(outcome.report.dry_run);
        assert!(!outcome.report.recorded);
        assert_eq!(outcome.report.adapters.len(), 1);
        assert_eq!(outcome.report.adapters[0].adapter_id, "pi");
        assert_eq!(outcome.report.adapters[0].detection["status"], "available");
        assert_eq!(outcome.report.adapters[0].events_parsed, 5);
        assert_eq!(outcome.report.adapters[0].inserted, 0);
        assert_eq!(outcome.report.adapters[0].skipped, 5);
        assert_eq!(outcome.report.adapters[0].malformed, 0);
        assert_eq!(outcome.report.totals.parsed, 5);
        assert_eq!(store.query_events(&UsageQuery::default()).unwrap().len(), 0);
        let envelope = crate::json_envelope("usage ingest", outcome.report.to_value());
        assert_eq!(envelope["schema"], 1);
        assert_eq!(envelope["command"], "usage ingest");
        assert_eq!(envelope["data"]["dry_run"], true);
        assert_eq!(envelope["data"]["totals"]["parsed"], 5);

        // Opt-in disabled blocks writes.
        let err = run_usage_ingest(
            &store,
            &default_reg,
            &ingest_request("pi", &home, false),
            true,
            &mut empty,
        )
        .expect_err("opt-in disabled");
        assert!(err.to_string().contains("import_agent_sessions"));
        assert_eq!(store.query_events(&UsageQuery::default()).unwrap().len(), 0);

        let mut reg = Registry::new();
        reg.settings.usage.import_agent_sessions = true;

        // Declined confirmation aborts and writes nothing.
        let mut declined: &[u8] = b"n\n";
        let outcome = run_usage_ingest(
            &store,
            &reg,
            &ingest_request("pi", &home, false),
            false,
            &mut declined,
        )
        .expect("declined");
        assert_eq!(outcome.code, 1);
        assert!(outcome.aborted);
        assert_eq!(store.query_events(&UsageQuery::default()).unwrap().len(), 0);

        // Approved apply inserts events, health and compatibility.
        let mut approved: &[u8] = b"y\n";
        let outcome = run_usage_ingest(
            &store,
            &reg,
            &ingest_request("pi", &home, false),
            false,
            &mut approved,
        )
        .expect("apply");
        assert_eq!(outcome.code, 0);
        assert!(outcome.report.recorded);
        assert_eq!(outcome.report.adapters[0].inserted, 5);
        assert_eq!(outcome.report.adapters[0].duplicates, 0);
        assert_eq!(store.query_events(&UsageQuery::default()).unwrap().len(), 5);
        let health = store
            .get_adapter_health("pi")
            .unwrap()
            .expect("health stored");
        assert_eq!(health.status.as_deref(), Some("ok"));
        assert!(store.get_compatibility("pi").unwrap().is_some());
        let report_json = outcome.report.to_value().to_string();
        assert!(!report_json.contains("UMR_PROMPT_CANARY_SYNTHETIC"));

        // Re-run is idempotent: duplicates only.
        let outcome = run_usage_ingest(
            &store,
            &reg,
            &ingest_request("pi", &home, false),
            true,
            &mut empty,
        )
        .expect("re-run");
        assert_eq!(outcome.report.adapters[0].events_parsed, 5);
        assert_eq!(outcome.report.adapters[0].inserted, 0);
        assert_eq!(outcome.report.adapters[0].duplicates, 5);
        assert_eq!(store.query_events(&UsageQuery::default()).unwrap().len(), 5);
        let db_bytes = fs::read(dir.path.join("operations.sqlite")).unwrap();
        assert!(!String::from_utf8_lossy(&db_bytes).contains("UMR_PROMPT_CANARY_SYNTHETIC"));

        // record_usage_history=false parses but records nothing.
        let mut no_record = Registry::new();
        no_record.settings.usage.import_agent_sessions = true;
        no_record.settings.record_usage_history = false;
        let (_dir2, store2) = temp_store("ingest-no-record");
        let outcome = run_usage_ingest(
            &store2,
            &no_record,
            &ingest_request("pi", &home, false),
            true,
            &mut empty,
        )
        .expect("master switch off");
        assert!(!outcome.report.recorded);
        assert_eq!(outcome.report.adapters[0].events_parsed, 5);
        assert_eq!(outcome.report.adapters[0].inserted, 0);
        assert_eq!(
            store2.query_events(&UsageQuery::default()).unwrap().len(),
            0
        );
    }

    #[test]
    fn ingest_unknown_adapter_missing_data_malformed_and_adapters_listing() {
        let (_dir, store) = temp_store("ingest-validation");
        let mut empty = Cursor::new(Vec::<u8>::new());
        let reg = Registry::new();

        let home = TempDir::new("ingest-empty-home");
        let err = run_usage_ingest(
            &store,
            &reg,
            &ingest_request("nope", &home.path, true),
            true,
            &mut empty,
        )
        .expect_err("unknown adapter");
        let msg = err.to_string();
        assert!(msg.contains("pi") && msg.contains("claude-code") && msg.contains("antigravity"));

        // All adapters on an absent home -> NoData entries (devin: unsupported
        // because it is cloud-only), zero events.
        let outcome = run_usage_ingest(
            &store,
            &reg,
            &ingest_request("all", &home.path, true),
            true,
            &mut empty,
        )
        .expect("all empty");
        assert_eq!(
            outcome.report.adapters.len(),
            umr_adapters::usage::adapter_ids().len()
        );
        for adapter in &outcome.report.adapters {
            let expected = if adapter.adapter_id == "devin" {
                "unsupported"
            } else {
                "no_data"
            };
            assert_eq!(
                adapter.detection["status"], expected,
                "{}",
                adapter.adapter_id
            );
            assert_eq!(adapter.events_parsed, 0);
        }
        assert_eq!(outcome.report.totals.parsed, 0);

        // Malformed Pi fixture counts.
        let malformed_home = TempDir::new("ingest-malformed-home");
        stage_file(
            &malformed_home.path,
            ".pi/agent/sessions/--home-dev-demo-project--/malformed.jsonl",
            &usage_fixture_text("pi_v3_malformed.jsonl"),
        );
        let outcome = run_usage_ingest(
            &store,
            &reg,
            &ingest_request("pi", &malformed_home.path, true),
            true,
            &mut empty,
        )
        .expect("malformed");
        assert_eq!(outcome.report.adapters[0].events_parsed, 2);
        assert_eq!(outcome.report.adapters[0].skipped, 4);
        assert_eq!(outcome.report.adapters[0].malformed, 2);

        // Adapters listing merges all registered adapters + compatibility rows.
        let records = collect_integrations(&store).expect("integrations");
        let ids: std::collections::BTreeSet<&str> =
            records.iter().map(|r| r.agent_id.as_str()).collect();
        for expected in umr_adapters::usage::adapter_ids() {
            assert!(ids.contains(expected), "missing adapter {expected}");
        }
        assert!(ids.contains("copilot-cli"));
        assert!(ids.contains("antigravity"));
    }

    // -- OpenRouter CLI tests ------------------------------------------------

    use std::sync::{Arc, Mutex};
    use umr_usage::billing::{BillingError, BillingHttpResponse};

    const OR_CLI_FIX_GENERATION: &str =
        include_str!("../../umr-adapters/tests/fixtures/usage/openrouter_generation_credit.json");
    const OR_CLI_FIX_ACTIVITY: &str =
        include_str!("../../umr-adapters/tests/fixtures/usage/openrouter_activity_multi.json");
    const OR_CLI_FIX_CREDITS: &str =
        include_str!("../../umr-adapters/tests/fixtures/usage/openrouter_credits_grants.json");
    const OR_CLI_FIX_KEY: &str =
        include_str!("../../umr-adapters/tests/fixtures/usage/openrouter_key.json");

    type OrCliRecordedRequest = (String, String, Vec<(String, String)>);

    #[derive(Debug)]
    struct OrCliFakeHttp {
        routes: Mutex<Vec<(String, u16, String)>>,
        requests: Mutex<Vec<OrCliRecordedRequest>>,
    }

    impl OrCliFakeHttp {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                routes: Mutex::new(Vec::new()),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn set_route(&self, pattern: &str, status: u16, body: &str) {
            let mut routes = self.routes.lock().unwrap();
            if let Some(route) = routes.iter_mut().find(|r| r.0 == pattern) {
                route.1 = status;
                route.2 = body.to_string();
            } else {
                routes.push((pattern.to_string(), status, body.to_string()));
            }
        }

        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }

        fn requests(&self) -> Vec<OrCliRecordedRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn handle(
            &self,
            method: &str,
            url: &str,
            headers: &[(String, String)],
        ) -> Result<BillingHttpResponse, BillingError> {
            self.requests.lock().unwrap().push((
                method.to_string(),
                url.to_string(),
                headers.to_vec(),
            ));
            let routes = self.routes.lock().unwrap();
            let Some(route) = routes.iter().find(|r| url.contains(r.0.as_str())) else {
                return Err(BillingError::Http(
                    "unexpected request in fake OpenRouter http".to_string(),
                ));
            };
            Ok(BillingHttpResponse {
                status: route.1,
                headers: Vec::new(),
                body: route.2.clone(),
            })
        }
    }

    impl BillingHttp for OrCliFakeHttp {
        fn get(
            &self,
            url: &str,
            headers: &[(String, String)],
        ) -> Result<BillingHttpResponse, BillingError> {
            self.handle("GET", url, headers)
        }
    }

    fn or_cli_ctx(http: Arc<OrCliFakeHttp>) -> (OpenRouterCliContext, Arc<InMemorySecretStore>) {
        let backend = Arc::new(InMemorySecretStore::new());
        (
            OpenRouterCliContext {
                http,
                backend: backend.clone(),
            },
            backend,
        )
    }

    fn or_cli_seed_secret(backend: &InMemorySecretStore, key: &str, value: &str) {
        SecretStoreBackend::write(backend, SecretStore::Keychain, key, value)
            .expect("write secret");
    }

    fn or_cli_connect(
        store: &SqliteUsageStore,
        ctx: &OpenRouterCliContext,
        kind: &str,
        key_name: &str,
    ) {
        let mut reader = Cursor::new(Vec::<u8>::new());
        let code = run_openrouter_command(
            store,
            &Registry::new(),
            OpenRouterCommand::Connect {
                credential_ref: format!("keychain:{key_name}"),
                kind: kind.to_string(),
                label: None,
                no_validate: true,
                yes: true,
            },
            true,
            ctx,
            &mut reader,
        )
        .expect("connect seeded connection");
        assert_eq!(code, 0);
    }

    #[test]
    fn cli_parses_usage_openrouter_subcommands_and_flags() {
        let cli = crate::Cli::try_parse_from([
            "umr",
            "usage",
            "openrouter",
            "connect",
            "--credential-ref",
            "environment:OPENROUTER_API_KEY",
            "--kind",
            "management",
            "--yes",
        ])
        .expect("parse openrouter connect");
        match cli.command {
            crate::Command::Usage {
                cmd: UsageCommand::Openrouter { cmd },
                ..
            } => match cmd {
                OpenRouterCommand::Connect {
                    credential_ref,
                    kind,
                    no_validate,
                    yes,
                    ..
                } => {
                    assert_eq!(credential_ref, "environment:OPENROUTER_API_KEY");
                    assert_eq!(kind, "management");
                    assert!(!no_validate);
                    assert!(yes);
                }
                other => panic!("unexpected cmd: {other:?}"),
            },
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = crate::Cli::try_parse_from([
            "umr",
            "usage",
            "openrouter",
            "sync-activity",
            "--from",
            "2026-12-01",
            "--to",
            "2026-12-02",
            "--yes",
        ])
        .expect("parse sync-activity");
        match cli.command {
            crate::Command::Usage {
                cmd: UsageCommand::Openrouter { cmd },
                ..
            } => match cmd {
                OpenRouterCommand::SyncActivity {
                    days,
                    from,
                    to,
                    yes,
                } => {
                    assert!(days.is_none());
                    assert_eq!(from.as_deref(), Some("2026-12-01"));
                    assert_eq!(to.as_deref(), Some("2026-12-02"));
                    assert!(yes);
                }
                other => panic!("unexpected cmd: {other:?}"),
            },
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = crate::Cli::try_parse_from([
            "umr",
            "usage",
            "openrouter",
            "generation",
            "gen-1",
            "--enrich",
            "--yes",
        ])
        .expect("parse generation alias");
        match cli.command {
            crate::Command::Usage {
                cmd:
                    UsageCommand::Openrouter {
                        cmd:
                            OpenRouterCommand::Generation {
                                generation_id,
                                apply,
                                yes,
                            },
                    },
                ..
            } => {
                assert_eq!(generation_id, "gen-1");
                assert!(apply);
                assert!(yes);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = crate::Cli::try_parse_from([
            "umr",
            "usage",
            "openrouter",
            "purchases",
            "add",
            "--date",
            "2026-12-01",
            "--amount",
            "10.5",
            "--currency",
            "USD",
            "--fee",
            "0.25",
            "--kind",
            "manual",
            "--note",
            "top-up",
            "--yes",
        ])
        .expect("parse purchases add");
        match cli.command {
            crate::Command::Usage {
                cmd:
                    UsageCommand::Openrouter {
                        cmd:
                            OpenRouterCommand::Purchases {
                                cmd:
                                    Some(PurchasesCommand::Add {
                                        date,
                                        amount,
                                        currency,
                                        fee,
                                        kind,
                                        note,
                                        yes,
                                    }),
                            },
                    },
                ..
            } => {
                assert_eq!(date, "2026-12-01");
                assert_eq!(amount, 10.5);
                assert_eq!(currency, "USD");
                assert_eq!(fee, Some(0.25));
                assert_eq!(kind, "manual");
                assert_eq!(note.as_deref(), Some("top-up"));
                assert!(yes);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Default purchases list (no subcommand) and --help output parse.
        let cli = crate::Cli::try_parse_from(["umr", "usage", "openrouter", "purchases"])
            .expect("parse purchases list default");
        match cli.command {
            crate::Command::Usage {
                cmd:
                    UsageCommand::Openrouter {
                        cmd: OpenRouterCommand::Purchases { cmd: None },
                    },
                ..
            } => {}
            other => panic!("unexpected command: {other:?}"),
        }
        let help = crate::Cli::try_parse_from(["umr", "usage", "openrouter", "--help"])
            .expect_err("help exits early");
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = help.to_string();
        for expected in [
            "status",
            "connect",
            "rotate",
            "revoke",
            "sync-activity",
            "generation",
            "credits",
            "purchases",
            "reconcile",
        ] {
            assert!(text.contains(expected), "help missing {expected}: {text}");
        }
    }

    #[test]
    fn openrouter_status_connect_validation_confirm_and_secret_ref_only() {
        let (dir, store) = temp_store("or-connect");
        let http = OrCliFakeHttp::new();
        let (ctx, backend) = or_cli_ctx(http.clone());
        let reg = Registry::new();
        let canary = "sk-or-v1-OR_CLI_CONNECT_CANARY_9f3a";
        http.set_route("/key", 200, OR_CLI_FIX_KEY);

        // Unconfigured status is read-only and explicit.
        let mut reader = Cursor::new(Vec::<u8>::new());
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Status { validate: false },
            true,
            &ctx,
            &mut reader,
        )
        .expect("unconfigured status");
        assert_eq!(code, 0);
        assert!(store.list_openrouter_connections().unwrap().is_empty());
        assert_eq!(http.request_count(), 0);
        let unconfigured = openrouter_unconfigured_value();
        assert_eq!(unconfigured["configured"], false);
        assert_eq!(unconfigured["auth_status"], "not_connected");
        let envelope = crate::json_envelope("usage openrouter status", unconfigured);
        assert_eq!(envelope["schema"], 1);
        assert_eq!(envelope["command"], "usage openrouter status");

        // Raw API key and invalid refs are rejected before any prompt/network.
        for bad in [canary, "not-a-ref", "external_helper:foo", ""] {
            let err = run_openrouter_command(
                &store,
                &reg,
                OpenRouterCommand::Connect {
                    credential_ref: bad.to_string(),
                    kind: "auto".to_string(),
                    label: None,
                    no_validate: false,
                    yes: true,
                },
                true,
                &ctx,
                &mut Cursor::new(Vec::<u8>::new()),
            )
            .expect_err("invalid credential ref");
            assert!(!err.to_string().contains(canary));
        }
        assert!(store.list_openrouter_connections().unwrap().is_empty());
        assert_eq!(http.request_count(), 0);

        // Declined confirmation aborts with exit 1 and writes nothing.
        let env_name = format!("UMR_CLI_OR_ENV_{}", std::process::id());
        let env_canary = "sk-or-v1-OR_CLI_ENV_CANARY_7b2c";
        std::env::set_var(&env_name, env_canary);
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Connect {
                credential_ref: format!("environment:{env_name}"),
                kind: "auto".to_string(),
                label: Some("cli test".to_string()),
                no_validate: false,
                yes: false,
            },
            true,
            &ctx,
            &mut Cursor::new(b"n\n".to_vec()),
        )
        .expect("declined connect");
        assert_eq!(code, 1);
        assert!(store.list_openrouter_connections().unwrap().is_empty());
        assert_eq!(http.request_count(), 0);

        // --yes stores a SecretRef-only connection and validates via /key.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Connect {
                credential_ref: format!("environment:{env_name}"),
                kind: "auto".to_string(),
                label: Some("cli test".to_string()),
                no_validate: false,
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("connect yes");
        assert_eq!(code, 0);
        let connections = store.list_openrouter_connections().unwrap();
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].secret_ref, format!("environment:{env_name}"));
        assert_eq!(connections[0].auth_kind, "inference");
        assert_eq!(connections[0].label.as_deref(), Some("cli test"));
        assert_eq!(connections[0].status, "active");
        assert_eq!(http.request_count(), 1);
        let req = &http.requests()[0];
        assert_eq!(req.0, "GET");
        assert!(req.1.ends_with("/key"));
        assert!(req
            .2
            .iter()
            .any(|(k, v)| k == "Authorization" && v == &format!("Bearer {env_canary}")));

        // Status remains read-only without --validate; --validate refreshes auth health.
        let mut reader = Cursor::new(Vec::<u8>::new());
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Status { validate: false },
            true,
            &ctx,
            &mut reader,
        )
        .expect("status read-only");
        assert_eq!(code, 0);
        assert_eq!(http.request_count(), 1);
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Status { validate: true },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("status validate");
        assert_eq!(code, 0);
        assert_eq!(http.request_count(), 2);
        let stored = &store.list_openrouter_connections().unwrap()[0];
        assert!(stored.last_verified_at.is_some());
        assert_eq!(
            stored
                .capabilities_json
                .as_ref()
                .and_then(|c| c.get("auth_status"))
                .and_then(Value::as_str),
            Some("ok")
        );

        // Structured status JSON only carries the SecretRef, never key material.
        let client = openrouter_client(&ctx);
        let service = OpenRouterConnectionService::new(&client, &store, ctx.backend.clone());
        let report = service.status(&stored.id).expect("status report");
        let value = openrouter_status_value(&report);
        assert_eq!(value["configured"], true);
        assert_eq!(value["secret_ref"], format!("environment:{env_name}"));
        assert_eq!(value["credential_ref"], format!("environment:{env_name}"));
        assert_eq!(value["kind"], "inference");
        assert_eq!(value["auth_status"], "ok");
        assert_eq!(value["secret_ref_only"], true);
        let envelope = crate::json_envelope("usage openrouter status", value.clone());
        assert_eq!(envelope["schema"], 1);
        assert!(!serde_json::to_string(&envelope)
            .unwrap()
            .contains(env_canary));
        let human = render_or_status_human(&value);
        assert!(human.contains("SecretRef: environment:"));
        assert!(human.contains("Auth status: ok"));

        // SQLite bytes never contain the resolved secret value.
        let db_bytes = fs::read(dir.path.join("operations.sqlite")).unwrap();
        assert!(!String::from_utf8_lossy(&db_bytes).contains(env_canary));
        assert!(!String::from_utf8_lossy(&db_bytes).contains(canary));
        std::env::remove_var(&env_name);
        let _ = backend;
    }

    #[test]
    fn openrouter_rotate_revoke_confirm_and_revoked_blocks_calls() {
        let (dir, store) = temp_store("or-rotate-revoke");
        let http = OrCliFakeHttp::new();
        let (ctx, backend) = or_cli_ctx(http.clone());
        let reg = Registry::new();
        let old_canary = "sk-or-v1-OR_CLI_ROTATE_OLD_CANARY_1a2b";
        let new_canary = "sk-or-v1-OR_CLI_ROTATE_NEW_CANARY_3c4d";
        or_cli_seed_secret(&backend, "umr/test/or-cli-old", old_canary);
        or_cli_seed_secret(&backend, "umr/test/or-cli-new", new_canary);
        or_cli_connect(&store, &ctx, "inference", "umr/test/or-cli-old");
        http.set_route("/key", 200, OR_CLI_FIX_KEY);

        // Declined rotation leaves the stored connection unchanged and makes no call.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Rotate {
                credential_ref: "keychain:umr/test/or-cli-new".to_string(),
                kind: "auto".to_string(),
                yes: false,
            },
            true,
            &ctx,
            &mut Cursor::new(b"n\n".to_vec()),
        )
        .expect("declined rotate");
        assert_eq!(code, 1);
        assert_eq!(
            store.list_openrouter_connections().unwrap()[0].secret_ref,
            "keychain:umr/test/or-cli-old"
        );
        assert_eq!(http.request_count(), 0);

        // Rotate to new SecretRef validates via /key with the new credential.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Rotate {
                credential_ref: "keychain:umr/test/or-cli-new".to_string(),
                kind: "auto".to_string(),
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("rotate yes");
        assert_eq!(code, 0);
        let rotated = store.list_openrouter_connections().unwrap()[0].clone();
        assert_eq!(rotated.secret_ref, "keychain:umr/test/or-cli-new");
        assert!(rotated.rotated_at.is_some());
        assert!(rotated.last_verified_at.is_some());
        assert_eq!(http.request_count(), 1);
        let req = &http.requests()[0];
        assert!(req
            .2
            .iter()
            .any(|(k, v)| k == "Authorization" && v == &format!("Bearer {new_canary}")));
        assert!(!req.2.iter().any(|(_, v)| v.contains(old_canary)));

        // Kind change reconnects and records rotated_at.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Rotate {
                credential_ref: "keychain:umr/test/or-cli-new".to_string(),
                kind: "management".to_string(),
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("rotate kind change");
        assert_eq!(code, 0);
        let rotated = store.list_openrouter_connections().unwrap()[0].clone();
        assert_eq!(rotated.auth_kind, "management");
        assert!(rotated.rotated_at.is_some());

        // Declined revoke leaves status active.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Revoke { yes: false },
            true,
            &ctx,
            &mut Cursor::new(b"n\n".to_vec()),
        )
        .expect("declined revoke");
        assert_eq!(code, 1);
        assert_eq!(
            store.list_openrouter_connections().unwrap()[0].status,
            "active"
        );

        // Revoke marks the connection revoked locally with no network call.
        let before = http.request_count();
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Revoke { yes: true },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("revoke yes");
        assert_eq!(code, 0);
        let revoked = store.list_openrouter_connections().unwrap()[0].clone();
        assert_eq!(revoked.status, "revoked");
        assert!(revoked.revoked_at.is_some());
        assert_eq!(http.request_count(), before);

        // Revoked connection blocks further OpenRouter calls without network.
        let err = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::SyncActivity {
                days: Some(1),
                from: None,
                to: None,
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect_err("revoked blocks sync");
        assert!(err.to_string().contains("revoked"), "{err}");
        assert_eq!(http.request_count(), before);

        // No secrets in DB or rendered status values.
        let client = openrouter_client(&ctx);
        let service = OpenRouterConnectionService::new(&client, &store, ctx.backend.clone());
        let report = service.status(&revoked.id).expect("status report");
        let value = openrouter_status_value(&report);
        let rendered = serde_json::to_string(&value).unwrap();
        assert!(!rendered.contains(old_canary));
        assert!(!rendered.contains(new_canary));
        let db_bytes = fs::read(dir.path.join("operations.sqlite")).unwrap();
        assert!(!String::from_utf8_lossy(&db_bytes).contains(old_canary));
        assert!(!String::from_utf8_lossy(&db_bytes).contains(new_canary));

        // Missing connection errors are explicit for rotate/revoke.
        let (_dir2, empty_store) = temp_store("or-rotate-missing");
        let err = run_openrouter_command(
            &empty_store,
            &reg,
            OpenRouterCommand::Rotate {
                credential_ref: "keychain:umr/test/or-cli-new".to_string(),
                kind: "auto".to_string(),
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect_err("rotate missing");
        assert!(err.to_string().contains("no OpenRouter connection"));
        let err = run_openrouter_command(
            &empty_store,
            &reg,
            OpenRouterCommand::Revoke { yes: true },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect_err("revoke missing");
        assert!(err.to_string().contains("nothing to revoke"));
    }

    #[test]
    fn openrouter_sync_activity_validates_confirms_and_imports_aggregates_only() {
        let (_dir, store) = temp_store("or-sync-activity");
        let http = OrCliFakeHttp::new();
        let (ctx, backend) = or_cli_ctx(http.clone());
        let reg = Registry::new();
        http.set_route("/activity", 200, OR_CLI_FIX_ACTIVITY);
        or_cli_seed_secret(
            &backend,
            "umr/test/or-cli-sync",
            "sk-or-v1-OR_CLI_SYNC_CANARY",
        );
        or_cli_connect(&store, &ctx, "management", "umr/test/or-cli-sync");

        // Validation errors happen before network/prompt.
        for (days, from, to, needle) in [
            (Some(0), None, None, "--days"),
            (Some(1), Some("2026-12-01"), None, "not both"),
            (None, Some("bad-date"), None, "--from"),
        ] {
            let err = run_openrouter_command(
                &store,
                &reg,
                OpenRouterCommand::SyncActivity {
                    days,
                    from: from.map(str::to_string),
                    to: to.map(str::to_string),
                    yes: true,
                },
                true,
                &ctx,
                &mut Cursor::new(Vec::<u8>::new()),
            )
            .expect_err("sync validation");
            assert!(err.to_string().contains(needle), "{err}");
        }
        assert_eq!(http.request_count(), 0);

        // Declined confirmation aborts and writes nothing.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::SyncActivity {
                days: Some(1),
                from: None,
                to: None,
                yes: false,
            },
            true,
            &ctx,
            &mut Cursor::new(b"n\n".to_vec()),
        )
        .expect("declined sync");
        assert_eq!(code, 1);
        assert_eq!(http.request_count(), 0);
        assert!(store
            .query_activity_aggregates(&umr_usage::openrouter::OpenRouterAggregateQuery::default())
            .unwrap()
            .is_empty());

        // Approved sync imports aggregates and never creates usage events.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::SyncActivity {
                days: Some(1),
                from: None,
                to: None,
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("sync yes");
        assert_eq!(code, 0);
        assert_eq!(http.request_count(), 1);
        assert!(http.requests()[0].1.contains("/activity?date="));
        let aggregates = store
            .query_activity_aggregates(&umr_usage::openrouter::OpenRouterAggregateQuery::default())
            .unwrap();
        assert!(!aggregates.is_empty());
        assert!(aggregates.iter().all(|row| row.is_aggregate));
        assert!(store
            .query_events(&UsageQuery::default())
            .unwrap()
            .is_empty());

        // Not-configured (confirmed) returns a clear error without network.
        let (_dir2, empty_store) = temp_store("or-sync-missing");
        let before = http.request_count();
        let err = run_openrouter_command(
            &empty_store,
            &reg,
            OpenRouterCommand::SyncActivity {
                days: Some(1),
                from: None,
                to: None,
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect_err("sync not configured");
        assert!(err.to_string().contains("not configured"), "{err}");
        assert_eq!(http.request_count(), before);
    }

    #[test]
    fn openrouter_generation_read_lookup_apply_and_confirm() {
        let (dir, store) = temp_store("or-generation");
        let http = OrCliFakeHttp::new();
        let (ctx, backend) = or_cli_ctx(http.clone());
        let reg = Registry::new();
        let canary = "sk-or-v1-OR_CLI_GENERATION_CANARY";
        http.set_route("/generation", 200, OR_CLI_FIX_GENERATION);
        or_cli_seed_secret(&backend, "umr/test/or-cli-gen", canary);
        or_cli_connect(&store, &ctx, "inference", "umr/test/or-cli-gen");

        let gen_id = "gen-synth-or-credit-0001";
        let err = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Generation {
                generation_id: "bad id".to_string(),
                apply: false,
                yes: false,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect_err("invalid generation id");
        assert!(err.to_string().contains("generation id"));
        assert_eq!(http.request_count(), 0);

        // Default is a read-only lookup: one GET /generation, no writes.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Generation {
                generation_id: gen_id.to_string(),
                apply: false,
                yes: false,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("generation read");
        assert_eq!(code, 0);
        assert_eq!(http.request_count(), 1);
        assert!(http.requests()[0]
            .1
            .contains(&format!("/generation?id={gen_id}")));
        assert!(store.get_generation_link(gen_id).unwrap().is_none());
        assert!(store
            .query_events(&UsageQuery::default())
            .unwrap()
            .is_empty());

        // Declined --apply aborts before any extra network/write.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Generation {
                generation_id: gen_id.to_string(),
                apply: true,
                yes: false,
            },
            true,
            &ctx,
            &mut Cursor::new(b"n\n".to_vec()),
        )
        .expect("generation apply declined");
        assert_eq!(code, 1);
        assert_eq!(http.request_count(), 1);
        assert!(store.get_generation_link(gen_id).unwrap().is_none());

        // Confirmed --apply enriches/creates the event and generation link.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Generation {
                generation_id: gen_id.to_string(),
                apply: true,
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("generation apply yes");
        assert_eq!(code, 0);
        assert_eq!(http.request_count(), 2);
        let link = store
            .get_generation_link(gen_id)
            .unwrap()
            .expect("generation link stored");
        assert!(link.event_id.is_some());
        assert!(!store
            .query_events(&UsageQuery::default())
            .unwrap()
            .is_empty());
        let db_bytes = fs::read(dir.path.join("operations.sqlite")).unwrap();
        assert!(!String::from_utf8_lossy(&db_bytes).contains(canary));

        // Not-configured read-only lookup errors without network.
        let (_dir2, empty_store) = temp_store("or-generation-missing");
        let before = http.request_count();
        let err = run_openrouter_command(
            &empty_store,
            &reg,
            OpenRouterCommand::Generation {
                generation_id: gen_id.to_string(),
                apply: false,
                yes: false,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect_err("generation not configured");
        assert!(err.to_string().contains("not configured"), "{err}");
        assert_eq!(http.request_count(), before);
    }

    #[test]
    fn openrouter_credits_list_sync_confirm_and_json_shape() {
        let (_dir, store) = temp_store("or-credits");
        let http = OrCliFakeHttp::new();
        let (ctx, backend) = or_cli_ctx(http.clone());
        let reg = Registry::new();

        // Empty list is read-only and works unconfigured.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Credits {
                sync: false,
                key_hash: None,
                yes: false,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("credits list empty");
        assert_eq!(code, 0);
        assert_eq!(http.request_count(), 0);
        let value = openrouter_credits_list_value(&store).expect("credits list value");
        assert_eq!(value["count"], 0);
        assert!(value["latest"].is_null());
        assert_eq!(value["currencies_never_mixed"], true);
        let envelope = crate::json_envelope("usage openrouter credits", value);
        assert_eq!(envelope["schema"], 1);
        assert_eq!(envelope["command"], "usage openrouter credits");

        // Declined sync aborts before connection/network work.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Credits {
                sync: true,
                key_hash: None,
                yes: false,
            },
            true,
            &ctx,
            &mut Cursor::new(b"n\n".to_vec()),
        )
        .expect("credits sync declined");
        assert_eq!(code, 1);
        assert_eq!(http.request_count(), 0);
        assert!(store.latest_credits_snapshot().unwrap().is_none());

        // Confirmed sync without a connection errors cleanly, no network.
        let err = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Credits {
                sync: true,
                key_hash: None,
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect_err("credits sync not configured");
        assert!(err.to_string().contains("not configured"), "{err}");
        assert_eq!(http.request_count(), 0);

        // Approved sync fetches /credits + /key and stores snapshots.
        http.set_route("/credits", 200, OR_CLI_FIX_CREDITS);
        http.set_route("/key", 200, OR_CLI_FIX_KEY);
        or_cli_seed_secret(
            &backend,
            "umr/test/or-cli-credits",
            "sk-or-v1-OR_CLI_CREDITS_CANARY",
        );
        or_cli_connect(&store, &ctx, "inference", "umr/test/or-cli-credits");
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Credits {
                sync: true,
                key_hash: Some("key-hash-cli".to_string()),
                yes: true,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("credits sync yes");
        assert_eq!(code, 0);
        assert_eq!(http.request_count(), 2);
        let latest = store
            .latest_credits_snapshot()
            .unwrap()
            .expect("credits snapshot stored");
        assert!(latest.total_credits_nanos.is_some());
        assert!(latest.remaining_credit_nanos.is_some());
        let list_value = openrouter_credits_list_value(&store).expect("credits list");
        assert_eq!(list_value["count"], 1);
        assert_eq!(list_value["has_grants"], true);
        let list_envelope = crate::json_envelope("usage openrouter credits", list_value);
        assert_eq!(list_envelope["schema"], 1);
        let human = render_or_credits_human(&list_envelope["data"]);
        assert!(human.contains("OpenRouter credits snapshots: 1"));
        assert!(human.contains("Latest balance"));
    }

    #[test]
    fn openrouter_purchases_validation_list_and_reconcile_json_shapes() {
        let (_dir, store) = temp_store("or-purchases");
        let http = OrCliFakeHttp::new();
        let (ctx, _backend) = or_cli_ctx(http.clone());
        let reg = Registry::new();

        // Empty purchases list shape + schema-1 envelope.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Purchases { cmd: None },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("purchases empty list");
        assert_eq!(code, 0);
        let empty_list = openrouter_purchases_list_value(&store, None, None).unwrap();
        assert_eq!(empty_list["count"], 0);
        assert!(empty_list["rows"].as_array().unwrap().is_empty());
        let envelope = crate::json_envelope("usage openrouter purchases", empty_list.clone());
        assert_eq!(envelope["schema"], 1);
        assert_eq!(envelope["command"], "usage openrouter purchases");
        assert!(render_or_purchases_human(&empty_list).contains("No OpenRouter credit purchases"));

        // Validation failures never prompt, write or call network.
        let bad_cases: Vec<(OpenRouterCommand, &str)> = vec![
            (
                OpenRouterCommand::Purchases {
                    cmd: Some(PurchasesCommand::Add {
                        date: "bad-date".into(),
                        amount: 10.0,
                        currency: "USD".into(),
                        fee: None,
                        kind: "manual".into(),
                        note: None,
                        yes: true,
                    }),
                },
                "--date",
            ),
            (
                OpenRouterCommand::Purchases {
                    cmd: Some(PurchasesCommand::Add {
                        date: "2026-12-01".into(),
                        amount: 0.0,
                        currency: "USD".into(),
                        fee: None,
                        kind: "manual".into(),
                        note: None,
                        yes: true,
                    }),
                },
                "--amount",
            ),
            (
                OpenRouterCommand::Purchases {
                    cmd: Some(PurchasesCommand::Add {
                        date: "2026-12-01".into(),
                        amount: 10.0,
                        currency: "USD".into(),
                        fee: Some(-1.0),
                        kind: "manual".into(),
                        note: None,
                        yes: true,
                    }),
                },
                "--fee",
            ),
            (
                OpenRouterCommand::Purchases {
                    cmd: Some(PurchasesCommand::Add {
                        date: "2026-12-01".into(),
                        amount: 10.0,
                        currency: " ".into(),
                        fee: None,
                        kind: "manual".into(),
                        note: None,
                        yes: true,
                    }),
                },
                "--currency",
            ),
            (
                OpenRouterCommand::Purchases {
                    cmd: Some(PurchasesCommand::Add {
                        date: "2026-12-01".into(),
                        amount: 10.0,
                        currency: "us".into(),
                        fee: None,
                        kind: "manual".into(),
                        note: None,
                        yes: true,
                    }),
                },
                "--currency",
            ),
            (
                OpenRouterCommand::Purchases {
                    cmd: Some(PurchasesCommand::Add {
                        date: "2026-12-01".into(),
                        amount: 10.0,
                        currency: "USD".into(),
                        fee: None,
                        kind: "bogus".into(),
                        note: None,
                        yes: true,
                    }),
                },
                "--kind",
            ),
        ];
        for (cmd, needle) in bad_cases {
            let err = run_openrouter_command(
                &store,
                &reg,
                cmd,
                true,
                &ctx,
                &mut Cursor::new(Vec::<u8>::new()),
            )
            .expect_err("purchase validation");
            assert!(err.to_string().contains(needle), "{err}");
        }
        assert_eq!(
            openrouter_purchases_list_value(&store, None, None).unwrap()["count"],
            0
        );
        assert_eq!(http.request_count(), 0);

        // Declined confirmation aborts and writes nothing.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Purchases {
                cmd: Some(PurchasesCommand::Add {
                    date: "2026-12-01".into(),
                    amount: 10.0,
                    currency: "USD".into(),
                    fee: Some(0.5),
                    kind: "manual".into(),
                    note: Some("monthly top-up".into()),
                    yes: false,
                }),
            },
            true,
            &ctx,
            &mut Cursor::new(b"n\n".to_vec()),
        )
        .expect("purchase declined");
        assert_eq!(code, 1);
        assert_eq!(
            openrouter_purchases_list_value(&store, None, None).unwrap()["count"],
            0
        );

        // Approved purchase stores normalized values; duplicate is idempotent.
        let add_cmd = OpenRouterCommand::Purchases {
            cmd: Some(PurchasesCommand::Add {
                date: "2026-12-01".into(),
                amount: 10.0,
                currency: "usd".into(),
                fee: Some(0.5),
                kind: "manual".into(),
                note: Some("monthly top-up".into()),
                yes: true,
            }),
        };
        for _ in 0..2 {
            let code = run_openrouter_command(
                &store,
                &reg,
                add_cmd.clone(),
                true,
                &ctx,
                &mut Cursor::new(Vec::<u8>::new()),
            )
            .expect("purchase add yes");
            assert_eq!(code, 0);
        }
        // Add a second purchase in a different currency on another date.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Purchases {
                cmd: Some(PurchasesCommand::Add {
                    date: "2026-12-15".into(),
                    amount: 5.0,
                    currency: "EUR".into(),
                    fee: None,
                    kind: "manual".into(),
                    note: None,
                    yes: true,
                }),
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("purchase add eur");
        assert_eq!(code, 0);
        let list_value = openrouter_purchases_list_value(&store, None, None).unwrap();
        assert_eq!(list_value["count"], 2);
        let rows = list_value["purchases"].as_array().unwrap();
        let usd = rows
            .iter()
            .find(|p| p["currency"] == "USD")
            .expect("usd purchase");
        assert_eq!(usd["credit_amount_nanos"], 10_000_000_000_i64);
        assert_eq!(usd["platform_fee_nanos"], 500_000_000_i64);
        assert_eq!(usd["total_charged_nanos"], 10_500_000_000_i64);
        assert_eq!(usd["source"], "manual");
        assert_eq!(usd["notes"], "monthly top-up");
        assert_eq!(usd["purchased_at"], "2026-12-01T00:00:00Z");
        let filtered =
            openrouter_purchases_list_value(&store, Some("2026-12-10T00:00:00Z"), None).unwrap();
        assert_eq!(filtered["count"], 1);
        assert_eq!(filtered["purchases"][0]["currency"], "EUR");
        let human = render_or_purchases_human(&list_value);
        assert!(human.contains("Credit amount"));
        assert!(human.contains("USD"));
        assert!(human.contains("EUR"));

        // List subcommand (with filters) returns the same shape and schema 1.
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Purchases {
                cmd: Some(PurchasesCommand::List {
                    from: Some("2026-12-10".into()),
                    to: None,
                }),
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("purchases list subcommand");
        assert_eq!(code, 0);
        let envelope = crate::json_envelope("usage openrouter purchases list", filtered);
        assert_eq!(envelope["schema"], 1);
        assert_eq!(envelope["command"], "usage openrouter purchases list");

        // Reconcile command validates filters and emits per-currency report.
        let err = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Reconcile {
                from: None,
                to: None,
                currency: Some("us".into()),
                period: None,
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect_err("reconcile bad currency");
        assert!(err.to_string().contains("--currency"));
        let err = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Reconcile {
                from: None,
                to: None,
                currency: None,
                period: Some("hourly".into()),
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect_err("reconcile bad period");
        assert!(err.to_string().contains("--period"));
        let code = run_openrouter_command(
            &store,
            &reg,
            OpenRouterCommand::Reconcile {
                from: Some("2026-12-01".into()),
                to: Some("2026-12-31".into()),
                currency: None,
                period: Some("monthly".into()),
            },
            true,
            &ctx,
            &mut Cursor::new(Vec::<u8>::new()),
        )
        .expect("reconcile command");
        assert_eq!(code, 0);

        let report = OpenRouterReconciliation::new(&store)
            .reconcile(
                &ReconciliationRequest::for_range(Some("2026-12-01"), Some("2026-12-31")),
                &now_rfc3339_utc(),
            )
            .expect("reconcile report");
        let value = openrouter_reconciliation_value(&report, None, Some("monthly"));
        assert_eq!(value["purchases"]["purchase_count"], 2);
        assert_eq!(
            value["financials"]["purchases_credit_amounts"]["by_currency"]["USD"]["nanos"],
            10_000_000_000_i64
        );
        assert_eq!(
            value["financials"]["purchases_credit_amounts"]["by_currency"]["EUR"]["nanos"],
            5_000_000_000_i64
        );
        // Anti-double-count: purchases are not counted as inference spend.
        assert!(report.financials.total_spend.is_empty());
        assert!(report.financials.total_inference_expense.is_empty());
        assert!(value["total_spend"].is_object());
        assert!(value["discrepancies"].is_array());
        assert_eq!(value["period"], "monthly");
        let envelope = crate::json_envelope("usage openrouter reconcile", value.clone());
        assert_eq!(envelope["schema"], 1);
        assert_eq!(envelope["command"], "usage openrouter reconcile");
        let human = render_or_reconcile_human(&report);
        assert!(human.contains("Anti-double-count"));
        assert!(human.contains("Purchases (prepaid asset"));

        // Currency filter annotates and narrows discrepancies.
        let filtered_value = openrouter_reconciliation_value(&report, Some("USD"), None);
        assert_eq!(filtered_value["currency_filter"], "USD");
    }

    #[test]
    fn openrouter_renderers_are_readable_and_do_not_expose_secrets() {
        let status = openrouter_unconfigured_value();
        let human = render_or_status_human(&status);
        assert!(human.contains("not configured"));

        let sync = json!({
            "status": "outside_api_window",
            "range": {"from": "2026-12-01", "to": "2026-12-02"},
            "imported": 2,
            "updated": 1,
            "duplicates": 0,
            "rejected": 0,
            "api_window_start": "2026-12-05",
            "api_window_end": "2026-12-20",
            "outside_window": ["2026-12-01"],
            "coverage_gaps": ["2026-12-01 outside API window"],
        });
        let human = render_or_sync_activity_human(&sync);
        assert!(human.contains("status=outside_api_window"));
        assert!(human.contains("Outside API window"));
        assert!(human.contains("Provider aggregates only"));

        let read = json!({
            "generation_id": "gen-1",
            "generation": {
                "model": "example/model",
                "provider_name": "Example Provider",
                "created_at": "2026-12-20T00:00:00Z",
                "total_cost": 0.01,
                "usage": 0.01,
                "is_byok": false,
            },
            "read_only": true,
        });
        let human = render_or_generation_read_human(&read);
        assert!(human.contains("read-only lookup"));
        assert!(human.contains("example/model"));

        let backfill = json!({
            "generation_id": "gen-1",
            "outcome": "created",
            "lookup_status": "enriched",
            "created_event": true,
            "enriched_event": false,
            "event_id": "evt_1",
            "resolved_model": "example/model",
            "upstream_provider": "Example Provider",
            "message": null,
        });
        let human = render_or_backfill_human(&backfill);
        assert!(human.contains("outcome=created"));
        assert!(human.contains("created=true"));

        let credits_sync = json!({
            "inserted": true,
            "duplicate": false,
            "snapshot": {
                "observed_at": "2026-12-20T00:00:00Z",
                "total_credits_nanos": 100_000_000_000_i64,
                "remaining_credit_nanos": 57_500_000_000_i64,
                "currency": "USD",
            },
            "lifetime_caveat": "lifetime totals",
        });
        let human = render_or_credits_human(&credits_sync);
        assert!(human.contains("OpenRouter credits snapshot"));
        assert!(human.contains("USD"));
        assert!(human.contains("Note: lifetime totals"));

        // Compatibility/integrations CLI merge includes ecosystem rows.
        let (_dir, store) = temp_store("integrations-ecosystem-cli");
        let records = collect_integrations(&store).expect("cli integrations");
        let ids: std::collections::BTreeSet<&str> =
            records.iter().map(|r| r.agent_id.as_str()).collect();
        assert_eq!(records.len(), 24);
        assert_eq!(ids.len(), 24);
        assert!(ids.contains("cursor"));
        assert!(ids.contains("qwen-code"));
        assert!(ids.contains("pi"));
        assert!(ids.contains("opencode"));
    }
}
