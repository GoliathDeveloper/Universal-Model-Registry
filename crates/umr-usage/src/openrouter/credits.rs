//! OpenRouter credits/key snapshots and manual/CSV credit purchases (OR-5.1).
//!
//! * `GET /credits` is captured as an [`OpenRouterCreditsSnapshot`] with
//!   dedupe bucketing by minute (`or_credits:<observed-bucket>`), optional
//!   grant fields left `None` when absent, and derived remaining balance
//!   (`total_credits - total_usage`). Reminder: `/credits` totals are lifetime
//!   account totals, not period totals.
//! * `GET /key` metadata/counters are optionally captured as an
//!   [`OpenRouterKeySnapshot`] for reconciliation only; sensitive/free-form
//!   fields (label, organization/user ids, workspace ids, policy text) are not
//!   persisted in `raw_source_json`.
//! * Credit purchases and platform fees have **no public list API**; records
//!   are supplied manually or from CSV (`source = manual|csv|mpp_purchase`).
//!   Validation rejects non-positive amounts, empty/invalid currencies,
//!   negative fees, and inconsistent `total_charged = credit + fee`. There is
//!   no POST purchases call anywhere in this module.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::billing::openrouter::{
    OpenRouterClient, OpenRouterCredential, OpenRouterCredits, OpenRouterKey,
};
use crate::event::{is_valid_currency, is_valid_rfc3339_utc};
use crate::openrouter::util::nanos_from_major;
use crate::openrouter::{
    OpenRouterCreditPurchase, OpenRouterCreditsSnapshot, OpenRouterKeySnapshot,
    OpenRouterServiceError, OpenRouterServiceResult, OpenRouterStore,
};

/// Result of capturing one `/credits` snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreditsSnapshotReport {
    pub snapshot: OpenRouterCreditsSnapshot,
    /// `true` when a new snapshot row was inserted (false = same-minute bucket
    /// duplicate ignored by the store).
    pub inserted: bool,
    pub duplicate: bool,
    /// Lifetime-vs-period caveat surfaced for report consumers.
    pub lifetime_caveat: String,
}

/// Result of capturing one `/key` snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeySnapshotReport {
    pub snapshot: OpenRouterKeySnapshot,
    pub inserted: bool,
    pub duplicate: bool,
}

/// `/credits` + `/key` snapshot capture service.
pub struct OpenRouterCreditsService<'a, S: OpenRouterStore + ?Sized> {
    client: &'a OpenRouterClient,
    store: &'a S,
}

impl<'a, S: OpenRouterStore + ?Sized> OpenRouterCreditsService<'a, S> {
    pub fn new(client: &'a OpenRouterClient, store: &'a S) -> Self {
        Self { client, store }
    }

    /// Fetch `GET /credits` and persist a deduped snapshot at `observed_at`.
    pub fn record_credits_snapshot(
        &self,
        credential: &OpenRouterCredential,
        observed_at: &str,
    ) -> OpenRouterServiceResult<CreditsSnapshotReport> {
        if !is_valid_rfc3339_utc(observed_at) {
            return Err(OpenRouterServiceError::Validation(
                "observed_at must be an RFC3339 UTC timestamp".to_string(),
            ));
        }
        let credits = self
            .client
            .get_credits(credential)
            .map_err(OpenRouterServiceError::from_api)?;
        let snapshot = map_credits_snapshot(&credits, observed_at);
        let inserted = self.store.insert_credits_snapshot(snapshot.clone())?;
        Ok(CreditsSnapshotReport {
            snapshot,
            inserted,
            duplicate: !inserted,
            lifetime_caveat: "GET /credits returns lifetime account totals with no period dimension; range comparisons are reported as a period mismatch".to_string(),
        })
    }

    /// Fetch `GET /key` and persist a deduped key-counter snapshot.
    pub fn record_key_snapshot(
        &self,
        credential: &OpenRouterCredential,
        key_hash: Option<&str>,
        observed_at: &str,
    ) -> OpenRouterServiceResult<KeySnapshotReport> {
        if !is_valid_rfc3339_utc(observed_at) {
            return Err(OpenRouterServiceError::Validation(
                "observed_at must be an RFC3339 UTC timestamp".to_string(),
            ));
        }
        let key = self
            .client
            .get_key(credential)
            .map_err(OpenRouterServiceError::from_api)?;
        let snapshot = map_key_snapshot(&key, key_hash, observed_at);
        let inserted = self.store.insert_key_snapshot(snapshot.clone())?;
        Ok(KeySnapshotReport {
            snapshot,
            inserted,
            duplicate: !inserted,
        })
    }

    /// Convenience: capture both `/credits` and `/key` snapshots with the same
    /// observation time. The key snapshot is only attempted if credits
    /// succeeded.
    pub fn capture_all(
        &self,
        credential: &OpenRouterCredential,
        key_hash: Option<&str>,
        observed_at: &str,
    ) -> OpenRouterServiceResult<(CreditsSnapshotReport, KeySnapshotReport)> {
        let credits = self.record_credits_snapshot(credential, observed_at)?;
        let key = self.record_key_snapshot(credential, key_hash, observed_at)?;
        Ok((credits, key))
    }

    /// Latest stored credits snapshot (if any).
    pub fn latest_credits_snapshot(
        &self,
    ) -> OpenRouterServiceResult<Option<OpenRouterCreditsSnapshot>> {
        Ok(self.store.latest_credits_snapshot()?)
    }
}

/// Build a normalized [`OpenRouterCreditsSnapshot`] from the `/credits` DTO.
pub fn map_credits_snapshot(
    credits: &OpenRouterCredits,
    observed_at: &str,
) -> OpenRouterCreditsSnapshot {
    let total_credits_nanos = nanos_from_major(credits.total_credits);
    let total_usage_nanos = nanos_from_major(credits.total_usage);
    let grant_credits_nanos = nanos_from_major(credits.grant_credits);
    let grant_usage_nanos = nanos_from_major(credits.grant_usage);
    let has_money = total_credits_nanos.is_some()
        || total_usage_nanos.is_some()
        || grant_credits_nanos.is_some()
        || grant_usage_nanos.is_some();
    let raw_source_json = serde_json::to_value(credits).ok();
    OpenRouterCreditsSnapshot {
        id: String::new(),
        idempotency_key: None,
        observed_at: observed_at.to_string(),
        total_credits_nanos,
        total_usage_nanos,
        grant_credits_nanos,
        grant_usage_nanos,
        remaining_credit_nanos: None, // derived by normalize
        currency: if has_money {
            Some("USD".to_string())
        } else {
            None
        },
        raw_source_json,
    }
    .normalize()
    .unwrap_or_default()
}

/// Build a normalized [`OpenRouterKeySnapshot`] from the `/key` DTO with a
/// safe structural `raw_source_json` (no label/org/user/workspace ids/policy).
pub fn map_key_snapshot(
    key: &OpenRouterKey,
    key_hash: Option<&str>,
    observed_at: &str,
) -> OpenRouterKeySnapshot {
    let usage_nanos = nanos_from_major(key.usage);
    let byok_usage_nanos = nanos_from_major(key.byok_usage);
    let usage_daily_nanos = nanos_from_major(key.usage_daily);
    let usage_weekly_nanos = nanos_from_major(key.usage_weekly);
    let usage_monthly_nanos = nanos_from_major(key.usage_monthly);
    let byok_usage_daily_nanos = nanos_from_major(key.byok_usage_daily);
    let byok_usage_weekly_nanos = nanos_from_major(key.byok_usage_weekly);
    let byok_usage_monthly_nanos = nanos_from_major(key.byok_usage_monthly);
    let limit_nanos = nanos_from_major(key.limit);
    let limit_remaining_nanos = nanos_from_major(key.limit_remaining);
    let has_money = [
        usage_nanos,
        byok_usage_nanos,
        usage_daily_nanos,
        usage_weekly_nanos,
        usage_monthly_nanos,
        byok_usage_daily_nanos,
        byok_usage_weekly_nanos,
        byok_usage_monthly_nanos,
        limit_nanos,
        limit_remaining_nanos,
    ]
    .iter()
    .any(Option::is_some);

    let mut raw = Map::new();
    for (name, value) in [
        ("usage_nanos", usage_nanos),
        ("byok_usage_nanos", byok_usage_nanos),
        ("usage_daily_nanos", usage_daily_nanos),
        ("usage_weekly_nanos", usage_weekly_nanos),
        ("usage_monthly_nanos", usage_monthly_nanos),
        ("byok_usage_daily_nanos", byok_usage_daily_nanos),
        ("byok_usage_weekly_nanos", byok_usage_weekly_nanos),
        ("byok_usage_monthly_nanos", byok_usage_monthly_nanos),
        ("limit_nanos", limit_nanos),
        ("limit_remaining_nanos", limit_remaining_nanos),
    ] {
        if let Some(v) = value {
            raw.insert(name.to_string(), json!(v));
        }
    }
    if let Some(v) = key.is_free_tier {
        raw.insert("is_free_tier".to_string(), json!(v));
    }
    if let Some(v) = key.is_management_key {
        raw.insert("is_management_key".to_string(), json!(v));
    }
    if let Some(v) = key.is_provisioning_key {
        raw.insert("is_provisioning_key".to_string(), json!(v));
    }
    if let Some(v) = key.include_byok_in_limit {
        raw.insert("include_byok_in_limit".to_string(), json!(v));
    }
    if let Some(v) = &key.limit_reset {
        raw.insert("limit_reset".to_string(), json!(v));
    }
    if let Some(v) = &key.expires_at {
        raw.insert("expires_at".to_string(), json!(v));
    }
    if let Some(v) = key.free_model_daily_requests {
        raw.insert("free_model_daily_requests".to_string(), json!(v));
    }
    let raw_source_json = if raw.is_empty() {
        None
    } else {
        Some(Value::Object(raw))
    };

    OpenRouterKeySnapshot {
        id: String::new(),
        idempotency_key: None,
        key_hash: key_hash.map(str::to_string),
        observed_at: observed_at.to_string(),
        usage_nanos,
        byok_usage_nanos,
        usage_daily_nanos,
        usage_weekly_nanos,
        usage_monthly_nanos,
        byok_usage_daily_nanos,
        byok_usage_weekly_nanos,
        byok_usage_monthly_nanos,
        limit_nanos,
        limit_remaining_nanos,
        is_free_tier: key.is_free_tier,
        currency: if has_money {
            Some("USD".to_string())
        } else {
            None
        },
        raw_source_json,
    }
    .normalize()
    .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Manual / CSV credit purchases
// ---------------------------------------------------------------------------

/// Result of recording one purchase record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PurchaseRecordReport {
    /// `true` when a new row was inserted; `false` means the idempotency key
    /// already existed (duplicate).
    pub inserted: bool,
    pub duplicate: bool,
    pub purchase: OpenRouterCreditPurchase,
}

/// Bulk CSV import report (currencies counted separately, never mixed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PurchaseCsvImportReport {
    pub inserted: usize,
    pub duplicates: usize,
    pub rejected: usize,
    /// Accepted row counts keyed by explicit uppercase currency (no FX/mixing).
    pub currencies: BTreeMap<String, usize>,
    pub purchases: Vec<OpenRouterCreditPurchase>,
    /// Safe row-level errors (line number + validation reason; no raw notes).
    pub errors: Vec<String>,
}

/// Service for manual/CSV credit purchase + fee records (no POST purchases).
pub struct OpenRouterPurchaseService<'a, S: OpenRouterStore + ?Sized> {
    store: &'a S,
}

impl<'a, S: OpenRouterStore + ?Sized> OpenRouterPurchaseService<'a, S> {
    pub fn new(store: &'a S) -> Self {
        Self { store }
    }

    /// Validate, normalize and insert one purchase record (`source` defaults to
    /// `manual`). Amount must be `> 0`; currency non-empty; fee/total `>= 0`;
    /// when both total and fee are supplied, `total = credit + fee`; when the
    /// fee is supplied without a total, the total is derived as `credit + fee`.
    pub fn record_purchase(
        &self,
        purchase: OpenRouterCreditPurchase,
        now: &str,
    ) -> OpenRouterServiceResult<PurchaseRecordReport> {
        if !is_valid_rfc3339_utc(now) {
            return Err(OpenRouterServiceError::Validation(
                "now must be an RFC3339 UTC timestamp".to_string(),
            ));
        }
        let normalized = validate_purchase(purchase, now)?;
        let inserted = self.store.insert_purchase(normalized.clone())?;
        Ok(PurchaseRecordReport {
            inserted,
            duplicate: !inserted,
            purchase: normalized,
        })
    }

    pub fn list_purchases(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> OpenRouterServiceResult<Vec<OpenRouterCreditPurchase>> {
        Ok(self.store.list_purchases(from, to)?)
    }

    /// Import purchases from CSV text. Required header columns:
    /// `purchased_at,credit_amount_nanos,currency`; optional:
    /// `platform_fee_nanos,total_charged_nanos,external_id,notes,idempotency_key`.
    /// Each row's currency is validated independently and never converted.
    pub fn import_csv(
        &self,
        csv: &str,
        now: &str,
    ) -> OpenRouterServiceResult<PurchaseCsvImportReport> {
        if !is_valid_rfc3339_utc(now) {
            return Err(OpenRouterServiceError::Validation(
                "now must be an RFC3339 UTC timestamp".to_string(),
            ));
        }
        let mut lines = csv
            .lines()
            .enumerate()
            .filter(|(_, line)| !line.trim().is_empty() && !line.trim_start().starts_with('#'));
        let Some((_, header_line)) = lines.next() else {
            return Err(OpenRouterServiceError::Validation(
                "purchase CSV is empty".to_string(),
            ));
        };
        let header = parse_csv_line(header_line).map_err(OpenRouterServiceError::Validation)?;
        let header_lower: Vec<String> = header.iter().map(|h| h.trim().to_lowercase()).collect();
        let find = |name: &str| header_lower.iter().position(|h| h == name);
        let idx_purchased = find("purchased_at").ok_or_else(|| {
            OpenRouterServiceError::Validation(
                "purchase CSV requires a purchased_at column".to_string(),
            )
        })?;
        let idx_amount = find("credit_amount_nanos").ok_or_else(|| {
            OpenRouterServiceError::Validation(
                "purchase CSV requires a credit_amount_nanos column".to_string(),
            )
        })?;
        let idx_currency = find("currency").ok_or_else(|| {
            OpenRouterServiceError::Validation(
                "purchase CSV requires a currency column (no silent currency mixing)".to_string(),
            )
        })?;
        let idx_fee = find("platform_fee_nanos");
        let idx_total = find("total_charged_nanos");
        let idx_external = find("external_id");
        let idx_notes = find("notes");
        let idx_idem = find("idempotency_key");

        let mut report = PurchaseCsvImportReport::default();
        for (line_no, line) in lines {
            let fields = match parse_csv_line(line) {
                Ok(fields) => fields,
                Err(err) => {
                    report.rejected += 1;
                    report.errors.push(format!("line {}: {}", line_no + 1, err));
                    continue;
                }
            };
            if fields.len() < header.len() {
                report.rejected += 1;
                report.errors.push(format!(
                    "line {}: expected {} columns, got {}",
                    line_no + 1,
                    header.len(),
                    fields.len()
                ));
                continue;
            }
            let field = |idx: Option<usize>| -> Option<String> {
                idx.and_then(|i| fields.get(i))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            };
            let parse_opt_nanos = |idx: Option<usize>, name: &str| -> Result<Option<i64>, String> {
                match field(idx) {
                    None => Ok(None),
                    Some(text) => text
                        .parse::<i64>()
                        .map(Some)
                        .map_err(|_| format!("invalid {name} value")),
                }
            };
            let parsed = (|| -> Result<OpenRouterCreditPurchase, String> {
                let purchased_at = field(Some(idx_purchased))
                    .ok_or_else(|| "purchased_at must not be empty".to_string())?;
                let amount_text = field(Some(idx_amount))
                    .ok_or_else(|| "credit_amount_nanos must not be empty".to_string())?;
                let credit_amount_nanos = amount_text
                    .parse::<i64>()
                    .map_err(|_| "invalid credit_amount_nanos value".to_string())?;
                let currency = field(Some(idx_currency))
                    .ok_or_else(|| "currency must not be empty".to_string())?;
                let platform_fee_nanos = parse_opt_nanos(idx_fee, "platform_fee_nanos")?;
                let total_charged_nanos = parse_opt_nanos(idx_total, "total_charged_nanos")?;
                let external_id = field(idx_external);
                let notes = field(idx_notes);
                let idempotency_key = field(idx_idem);
                Ok(OpenRouterCreditPurchase {
                    id: String::new(),
                    idempotency_key,
                    external_id,
                    purchased_at,
                    credit_amount_nanos,
                    platform_fee_nanos,
                    total_charged_nanos,
                    currency,
                    source: "csv".to_string(),
                    notes,
                    raw_source_json: None,
                    recorded_at: now.to_string(),
                })
            })();
            let purchase = match parsed {
                Ok(purchase) => match validate_purchase(purchase, now) {
                    Ok(p) => p,
                    Err(OpenRouterServiceError::Validation(msg)) => {
                        report.rejected += 1;
                        report.errors.push(format!("line {}: {}", line_no + 1, msg));
                        continue;
                    }
                    Err(err) => return Err(err),
                },
                Err(msg) => {
                    report.rejected += 1;
                    report.errors.push(format!("line {}: {}", line_no + 1, msg));
                    continue;
                }
            };
            let inserted = self.store.insert_purchase(purchase.clone())?;
            *report
                .currencies
                .entry(purchase.currency.clone())
                .or_insert(0) += 1;
            if inserted {
                report.inserted += 1;
            } else {
                report.duplicates += 1;
            }
            report.purchases.push(purchase);
        }
        Ok(report)
    }
}

/// Validate and normalize a manual/CSV purchase record. Errors are safe field
/// validation messages (they never echo notes/raw content).
pub fn validate_purchase(
    mut purchase: OpenRouterCreditPurchase,
    now: &str,
) -> OpenRouterServiceResult<OpenRouterCreditPurchase> {
    if purchase.purchased_at.trim().is_empty() {
        return Err(OpenRouterServiceError::Validation(
            "purchased_at must not be empty".to_string(),
        ));
    }
    if !is_valid_rfc3339_utc(&purchase.purchased_at) {
        return Err(OpenRouterServiceError::Validation(
            "purchased_at must be an RFC3339 UTC timestamp".to_string(),
        ));
    }
    if purchase.credit_amount_nanos <= 0 {
        return Err(OpenRouterServiceError::Validation(
            "credit_amount_nanos must be > 0".to_string(),
        ));
    }
    if let Some(fee) = purchase.platform_fee_nanos {
        if fee < 0 {
            return Err(OpenRouterServiceError::Validation(
                "platform_fee_nanos must be >= 0".to_string(),
            ));
        }
    }
    if let Some(total) = purchase.total_charged_nanos {
        if total < 0 {
            return Err(OpenRouterServiceError::Validation(
                "total_charged_nanos must be >= 0".to_string(),
            ));
        }
        if total < purchase.credit_amount_nanos {
            return Err(OpenRouterServiceError::Validation(
                "total_charged_nanos must be >= credit_amount_nanos".to_string(),
            ));
        }
        if let Some(fee) = purchase.platform_fee_nanos {
            let expected = purchase.credit_amount_nanos.saturating_add(fee);
            if total != expected {
                return Err(OpenRouterServiceError::Validation(
                    "total_charged_nanos must equal credit_amount_nanos + platform_fee_nanos"
                        .to_string(),
                ));
            }
        }
    } else if let Some(fee) = purchase.platform_fee_nanos {
        purchase.total_charged_nanos = Some(purchase.credit_amount_nanos.saturating_add(fee));
    }
    let currency = purchase.currency.trim().to_ascii_uppercase();
    if currency.is_empty() {
        return Err(OpenRouterServiceError::Validation(
            "currency must not be empty".to_string(),
        ));
    }
    if !is_valid_currency(&currency) {
        return Err(OpenRouterServiceError::Validation(
            "currency must be a 3-letter uppercase ISO-4217 code".to_string(),
        ));
    }
    purchase.currency = currency;
    let source = purchase.source.trim().to_ascii_lowercase();
    if !source.is_empty() && !matches!(source.as_str(), "manual" | "csv" | "mpp_purchase") {
        return Err(OpenRouterServiceError::Validation(
            "source must be one of: manual, csv, mpp_purchase".to_string(),
        ));
    }
    if !source.is_empty() {
        purchase.source = source;
    } else if purchase.source.trim().is_empty() {
        purchase.source = "manual".to_string();
    }
    if purchase.recorded_at.trim().is_empty() {
        purchase.recorded_at = now.to_string();
    }
    if !is_valid_rfc3339_utc(&purchase.recorded_at) {
        return Err(OpenRouterServiceError::Validation(
            "recorded_at must be an RFC3339 UTC timestamp".to_string(),
        ));
    }
    purchase
        .normalize()
        .map_err(OpenRouterServiceError::Validation)
}

/// Minimal RFC-4180-ish CSV line splitter (supports double-quoted fields and
/// doubled quotes inside quotes). Does not read files or execute anything.
fn parse_csv_line(line: &str) -> Result<Vec<String>, String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                if in_quotes {
                    if chars.peek() == Some(&'"') {
                        current.push('"');
                        chars.next();
                    } else {
                        in_quotes = false;
                    }
                } else if current.is_empty() {
                    in_quotes = true;
                } else {
                    current.push('"');
                }
            }
            ',' if !in_quotes => {
                fields.push(current.trim().to_string());
                current.clear();
            }
            other => current.push(other),
        }
    }
    if in_quotes {
        return Err("unterminated quoted CSV field".to_string());
    }
    fields.push(current.trim().to_string());
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openrouter::test_support::{test_credential, FakeStore, MockHttp};
    use crate::openrouter::OpenRouterStore;
    use std::sync::Arc;

    const FIX_CREDITS_GRANTS: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_credits_grants.json");
    const FIX_CREDITS_NO_GRANTS: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_credits_no_grants.json"
    );
    const FIX_KEY: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_key.json");

    #[test]
    fn t_or_08_credits_snapshot_optional_grants_dedupe_and_key_snapshot() {
        let (_backend, credential) = test_credential("sk-or-v1-credits-test");
        let http = Arc::new(MockHttp::new());
        http.add_persistent("/credits", 200, FIX_CREDITS_NO_GRANTS);
        http.add_persistent("/key", 200, FIX_KEY);
        let client = OpenRouterClient::new(http.clone());
        let store = FakeStore::new();
        let svc = OpenRouterCreditsService::new(&client, &store);
        let first = svc
            .record_credits_snapshot(&credential, "2026-12-20T10:00:10Z")
            .unwrap();
        assert!(first.inserted);
        assert_eq!(first.snapshot.total_credits_nanos, Some(25_000_000_000));
        assert_eq!(first.snapshot.total_usage_nanos, Some(3_000_000_000));
        assert_eq!(first.snapshot.remaining_credit_nanos, Some(22_000_000_000));
        assert_eq!(first.snapshot.grant_credits_nanos, None);
        assert_eq!(first.snapshot.grant_usage_nanos, None);
        assert_eq!(first.snapshot.currency.as_deref(), Some("USD"));

        // Same minute bucket dedupes.
        let second = svc
            .record_credits_snapshot(&credential, "2026-12-20T10:00:50Z")
            .unwrap();
        assert!(!second.inserted);
        assert!(second.duplicate);
        assert_eq!(store.credits_snapshots().len(), 1);
        assert_eq!(
            first.snapshot.idempotency_key.as_deref(),
            Some("or_credits:2026-12-20T10:00:00Z")
        );

        // A later bucket inserts; latest is the newest.
        let third = svc
            .record_credits_snapshot(&credential, "2026-12-20T10:01:05Z")
            .unwrap();
        assert!(third.inserted);
        assert_eq!(store.credits_snapshots().len(), 2);
        assert_eq!(
            store
                .latest_credits_snapshot()
                .unwrap()
                .unwrap()
                .observed_at,
            "2026-12-20T10:01:05Z"
        );

        // Grants fixture includes optional fields, remaining still = credits - usage.
        let http_g = Arc::new(MockHttp::new());
        http_g.add_persistent("/credits", 200, FIX_CREDITS_GRANTS);
        let client_g = OpenRouterClient::new(http_g);
        let store_g = FakeStore::new();
        let svc_g = OpenRouterCreditsService::new(&client_g, &store_g);
        let grants = svc_g
            .record_credits_snapshot(&credential, "2026-12-20T10:00:00Z")
            .unwrap();
        assert_eq!(grants.snapshot.total_credits_nanos, Some(100_000_000_000));
        assert_eq!(grants.snapshot.total_usage_nanos, Some(42_500_000_000));
        assert_eq!(grants.snapshot.grant_credits_nanos, Some(5_000_000_000));
        assert_eq!(grants.snapshot.grant_usage_nanos, Some(1_250_000_000));
        assert_eq!(grants.snapshot.remaining_credit_nanos, Some(57_500_000_000));

        // Key snapshot maps string counters and excludes sensitive raw fields.
        let key_report = svc
            .record_key_snapshot(&credential, Some("keyhash-synth"), "2026-12-20T10:00:10Z")
            .unwrap();
        assert!(key_report.inserted);
        assert_eq!(key_report.snapshot.usage_nanos, Some(32_750_000_000));
        assert_eq!(key_report.snapshot.byok_usage_nanos, Some(4_000_000_000));
        assert_eq!(key_report.snapshot.usage_daily_nanos, Some(1_250_000_000));
        assert_eq!(key_report.snapshot.limit_nanos, Some(50_000_000_000));
        assert_eq!(
            key_report.snapshot.limit_remaining_nanos,
            Some(17_250_000_000)
        );
        assert_eq!(key_report.snapshot.is_free_tier, Some(false));
        let raw = key_report.snapshot.raw_source_json.unwrap().to_string();
        assert!(!raw.contains("organization_id"));
        assert!(!raw.contains("creator_user_id"));
        assert!(!raw.contains("umr-synthetic-key-label"));
        let key_again = svc
            .record_key_snapshot(&credential, Some("keyhash-synth"), "2026-12-20T10:00:50Z")
            .unwrap();
        assert!(!key_again.inserted);
    }

    #[test]
    fn t_or_07_purchase_validation_and_csv_import_keep_currencies_separate() {
        let store = FakeStore::new();
        let svc = OpenRouterPurchaseService::new(&store);
        let now = "2026-12-20T12:00:00Z";
        let base = OpenRouterCreditPurchase {
            purchased_at: "2026-12-20T09:00:00Z".into(),
            credit_amount_nanos: 5_000_000_000,
            platform_fee_nanos: Some(100_000_000),
            currency: "USD".into(),
            external_id: Some("pay_1".into()),
            ..OpenRouterCreditPurchase::default()
        };
        let report = svc.record_purchase(base.clone(), now).unwrap();
        assert!(report.inserted);
        assert_eq!(report.purchase.total_charged_nanos, Some(5_100_000_000));
        assert_eq!(report.purchase.source, "manual");
        let dup = svc.record_purchase(base.clone(), now).unwrap();
        assert!(!dup.inserted);
        assert!(dup.duplicate);
        assert_eq!(store.purchases().len(), 1);

        // Validation failures.
        let zero = OpenRouterCreditPurchase {
            credit_amount_nanos: 0,
            ..base.clone()
        };
        assert!(svc.record_purchase(zero, now).is_err());
        let neg_fee = OpenRouterCreditPurchase {
            platform_fee_nanos: Some(-1),
            external_id: Some("pay_2".into()),
            ..base.clone()
        };
        assert!(svc.record_purchase(neg_fee, now).is_err());
        let empty_currency = OpenRouterCreditPurchase {
            currency: "".into(),
            external_id: Some("pay_3".into()),
            ..base.clone()
        };
        assert!(svc.record_purchase(empty_currency, now).is_err());
        let bad_total = OpenRouterCreditPurchase {
            total_charged_nanos: Some(5_200_000_000),
            external_id: Some("pay_4".into()),
            ..base.clone()
        };
        assert!(svc.record_purchase(bad_total, now).is_err());

        // CSV import: two currencies remain separate, bad row rejected.
        let csv = "\
purchased_at,credit_amount_nanos,platform_fee_nanos,total_charged_nanos,currency,external_id,notes
2026-12-01T00:00:00Z,1000000000,50000000,1050000000,USD,csv_usd_1,initial
2026-12-02T00:00:00Z,2000000000,,,EUR,csv_eur_1,
2026-12-03T00:00:00Z,0,0,0,USD,csv_bad,invalid
";
        let imported = svc.import_csv(csv, now).unwrap();
        assert_eq!(imported.inserted, 2);
        assert_eq!(imported.rejected, 1);
        assert_eq!(imported.currencies.get("USD"), Some(&1));
        assert_eq!(imported.currencies.get("EUR"), Some(&1));
        assert_eq!(imported.errors.len(), 1);
        assert_eq!(store.purchases().len(), 3);
    }
}
