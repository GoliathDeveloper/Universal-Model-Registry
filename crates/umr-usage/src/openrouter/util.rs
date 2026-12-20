//! Small internal helpers shared by the OpenRouter service modules: UTC date
//! arithmetic (for the rolling completed-day `/activity` window), major-unit to
//! nano conversion, and seconds-to-milliseconds parsing.

use crate::cost::major_units_to_nanos;
use crate::event::{format_rfc3339_utc, parse_rfc3339_utc_epoch_secs};

/// Default documented `/activity` rolling completed-UTC-day window (days).
pub const OPENROUTER_ACTIVITY_WINDOW_DAYS: usize = 30;
/// Maximum raw-path analytics query interval (days, inclusive boundary 31d).
pub const ANALYTICS_RAW_MAX_RANGE_SECS: i64 = 31 * 86_400;

/// Parse a `YYYY-MM-DD` UTC date into epoch days (validating the calendar date).
pub(crate) fn date_to_day(date: &str) -> Option<i64> {
    let trimmed = date.trim();
    if trimmed.len() != 10 {
        return None;
    }
    let secs = parse_rfc3339_utc_epoch_secs(&format!("{trimmed}T00:00:00Z"))?;
    Some(secs.div_euclid(86_400))
}

/// `true` when `date` is a valid `YYYY-MM-DD` UTC calendar date.
pub(crate) fn is_valid_date(date: &str) -> bool {
    date_to_day(date).is_some()
}

/// Format epoch days as `YYYY-MM-DD`.
pub(crate) fn day_to_date(day: i64) -> String {
    let ts = format_rfc3339_utc(day.saturating_mul(86_400));
    ts[..10].to_string()
}

/// Extract the UTC `YYYY-MM-DD` day from an RFC3339 UTC timestamp.
pub(crate) fn utc_day_from_timestamp(timestamp: &str) -> Option<String> {
    let secs = parse_rfc3339_utc_epoch_secs(timestamp)?;
    Some(format_rfc3339_utc(secs)[..10].to_string())
}

/// The rolling window of completed UTC days ending yesterday: `days` days
/// inclusive `[today - days, today - 1]` relative to `now`.
pub(crate) fn completed_activity_window(
    now: &str,
    days: usize,
) -> Result<(String, String), String> {
    let today = utc_day_from_timestamp(now)
        .ok_or_else(|| "now must be an RFC3339 UTC timestamp".to_string())?;
    let today_day = date_to_day(&today).ok_or_else(|| "invalid current UTC day".to_string())?;
    let window = days.max(1) as i64;
    let end_day = today_day - 1;
    let start_day = end_day - (window - 1);
    Ok((day_to_date(start_day), day_to_date(end_day)))
}

/// Expand an inclusive `YYYY-MM-DD` range into individual dates, rejecting
/// invalid dates, inverted ranges and absurdly large spans.
pub(crate) fn expand_date_range(from: &str, to: &str) -> Result<Vec<String>, String> {
    let from_day = date_to_day(from)
        .ok_or_else(|| format!("invalid start date {from:?} (expected YYYY-MM-DD)"))?;
    let to_day =
        date_to_day(to).ok_or_else(|| format!("invalid end date {to:?} (expected YYYY-MM-DD)"))?;
    if from_day > to_day {
        return Err("date range start must not be after end".to_string());
    }
    let span = to_day - from_day + 1;
    if span > 3660 {
        return Err("date range is too large (maximum 3660 days)".to_string());
    }
    let mut out = Vec::with_capacity(span as usize);
    for day in from_day..=to_day {
        out.push(day_to_date(day));
    }
    Ok(out)
}

/// Convert a major-unit (e.g. USD) floating amount to integer nanos, returning
/// `None` for missing/non-finite/negative values (never fabricates zero).
pub(crate) fn nanos_from_major(amount: Option<f64>) -> Option<i64> {
    amount.and_then(major_units_to_nanos)
}

/// Convert a seconds-valued float (OpenRouter generation `latency` /
/// `generation_time` / `moderation_latency`) to whole milliseconds.
pub(crate) fn secs_to_ms(seconds: Option<f64>) -> Option<u64> {
    let value = seconds?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let ms = (value * 1000.0).round();
    if !ms.is_finite() || ms < 0.0 || ms > u64::MAX as f64 {
        return None;
    }
    Some(ms as u64)
}

/// Normalise a date-or-timestamp filter into a `YYYY-MM-DD` date prefix.
pub(crate) fn date_prefix(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() >= 10 && is_valid_date(&trimmed[..10]) {
        return Some(trimmed[..10].to_string());
    }
    None
}

/// `true` when `date` falls inside an optional inclusive `[from, to]` range.
pub(crate) fn date_in_optional_range(date: &str, from: Option<&str>, to: Option<&str>) -> bool {
    if let Some(from) = from.and_then(date_prefix) {
        if date < from.as_str() {
            return false;
        }
    }
    if let Some(to) = to.and_then(date_prefix) {
        if date > to.as_str() {
            return false;
        }
    }
    true
}
