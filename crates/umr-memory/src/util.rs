//! Shared small helpers for Stage 1 ArcadeDB code.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// Extract the `result` array from an ArcadeDB HTTP response.
pub(crate) fn result_rows(value: &Value) -> Vec<Value> {
    value
        .get("result")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Extract a row's record id (`@rid` or `rid`) as a string.
pub(crate) fn row_rid(row: &Value) -> Option<String> {
    for key in ["@rid", "rid"] {
        if let Some(text) = row.get(key).and_then(Value::as_str) {
            if is_valid_rid(text) {
                return Some(text.to_string());
            }
        }
    }
    None
}

/// Validate an ArcadeDB record id (`#bucket:position`).
pub(crate) fn is_valid_rid(rid: &str) -> bool {
    let Some(rest) = rid.strip_prefix('#') else {
        return false;
    };
    let Some((bucket, pos)) = rest.split_once(':') else {
        return false;
    };
    !bucket.is_empty()
        && !pos.is_empty()
        && bucket.chars().all(|c| c.is_ascii_digit())
        && pos.chars().all(|c| c.is_ascii_digit())
}

/// Current UTC time as seconds since the Unix epoch.
pub(crate) fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Format Unix epoch seconds as RFC3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_rfc3339(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Parse RFC3339 UTC (`YYYY-MM-DDTHH:MM:SSZ` optionally with fractional
/// seconds) or integer epoch seconds into Unix epoch seconds.
pub fn parse_timestamp_epoch(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<i64>() {
        return Some(secs);
    }
    let s = trimmed.strip_suffix('Z')?;
    let (date, time) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let time_core = time.split('.').next().unwrap_or(time);
    let mut time_parts = time_core.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    if time_parts.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let days = days_from_civil(year, month as i64, day as i64);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_roundtrip_and_parse() {
        let formatted = format_rfc3339(1_700_000_000);
        assert!(formatted.ends_with('Z'));
        assert_eq!(parse_timestamp_epoch(&formatted), Some(1_700_000_000));
        assert_eq!(parse_timestamp_epoch("1700000000"), Some(1_700_000_000));
        assert_eq!(parse_timestamp_epoch("not-a-date"), None);
    }

    #[test]
    fn rid_validation_and_extraction() {
        assert!(is_valid_rid("#12:34"));
        assert!(!is_valid_rid("Step#12:34"));
        assert!(!is_valid_rid("#12:"));
        let row = serde_json::json!({"@rid": "#1:2"});
        assert_eq!(row_rid(&row).as_deref(), Some("#1:2"));
        let row = serde_json::json!({"rid": "#3:4"});
        assert_eq!(row_rid(&row).as_deref(), Some("#3:4"));
    }
}
