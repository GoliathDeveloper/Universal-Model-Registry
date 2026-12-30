//! Opt-in FX conversion between currencies using a user-supplied rate table.
//!
//! Core usage accounting never converts currencies automatically — totals stay
//! per-currency ([`CurrencyTotals`]). FX conversion is an explicit, opt-in
//! presentation/analysis step: the caller supplies a rate table (by default
//! read from `~/.config/umr/fx-rates.json`, or `$UMR_FX_RATES`), and
//! conversions are computed with integer nano-unit arithmetic (no floating
//! point in the result).
//!
//! Rate table JSON shape:
//!
//! ```json
//! {
//!   "base": "USD",
//!   "as_of": "2026-01-15",
//!   "source": "manual",
//!   "rates": { "USD": 1, "EUR": "0.92", "GBP": 0.79 }
//! }
//! ```
//!
//! `rates` expresses units of each currency per 1 unit of `base` (rates may be
//! JSON numbers or decimal strings; values are stored as integer nano-units,
//! scale 1e9). Currencies without a rate are never guessed — they are reported
//! as unconverted.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::money::{normalize_currency_key, CurrencyAmount, CurrencyTotals, UNSPECIFIED_CURRENCY};

/// Fixed-point scale for rates: 1.0 is represented as `1_000_000_000`.
pub const NANO_SCALE: i64 = 1_000_000_000;

/// Errors raised when loading or applying an FX rate table.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FxError {
    /// The table JSON was malformed or lacked a usable base/rate.
    #[error("invalid FX rate table: {0}")]
    InvalidTable(String),
    /// A currency has no rate in the table.
    #[error("no FX rate for currency '{currency}' (table base '{base}')")]
    MissingRate {
        /// Currency the caller asked to convert (to or from).
        currency: String,
        /// Base currency of the rate table.
        base: String,
    },
    /// The `unspecified` bucket cannot be converted.
    #[error("currency bucket '{0}' cannot be converted by FX")]
    UnspecifiedCurrency(String),
    /// The table file could not be read.
    #[error("failed to read FX rate table {path}: {message}")]
    Io {
        /// Path that failed to load.
        path: String,
        /// Underlying I/O error message.
        message: String,
    },
    /// No table was found at the default/configured path.
    #[error("FX rate table not found at {0}")]
    NotFound(String),
}

/// A loaded FX rate table: currencies quoted against [`base`](Self::base).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FxTable {
    /// Base currency (uppercase ISO-4217-style code).
    pub base: String,
    /// Currency → nano-units of that currency per 1 unit of `base`.
    pub rates: BTreeMap<String, i64>,
    /// Optional timestamp/date the rates were captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    /// Optional provenance label (e.g. `manual`, `ecb`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Result of converting a per-currency total map into one target currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrencyConversion {
    /// Target currency code (uppercase).
    pub target: String,
    /// Table base currency.
    pub base: String,
    /// Optional table timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    /// Optional table provenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Converted total in `target` (zero if nothing was convertible).
    pub total: CurrencyAmount,
    /// Original buckets that could not be converted (`unspecified` or missing
    /// rate), preserved per-currency and never guessed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unconverted: Vec<CurrencyAmount>,
}

impl FxTable {
    /// Parse a rate table from a JSON value (accepts numbers or decimal
    /// strings for rates).
    pub fn from_json_value(value: &Value) -> Result<Self, FxError> {
        let obj = value
            .as_object()
            .ok_or_else(|| FxError::InvalidTable("expected a JSON object".to_string()))?;
        let base_raw = obj
            .get("base")
            .and_then(Value::as_str)
            .ok_or_else(|| FxError::InvalidTable("missing string field 'base'".to_string()))?;
        let base = normalize_currency_key(Some(base_raw));
        if base == UNSPECIFIED_CURRENCY || !is_currency_code(&base) {
            return Err(FxError::InvalidTable(format!(
                "base currency '{base_raw}' must be a 3-letter code"
            )));
        }
        let rates_obj = obj
            .get("rates")
            .and_then(Value::as_object)
            .ok_or_else(|| FxError::InvalidTable("missing object field 'rates'".to_string()))?;
        if rates_obj.is_empty() {
            return Err(FxError::InvalidTable(
                "'rates' must not be empty".to_string(),
            ));
        }
        let mut rates = BTreeMap::new();
        for (raw_code, raw_rate) in rates_obj {
            let code = normalize_currency_key(Some(raw_code));
            if code == UNSPECIFIED_CURRENCY || !is_currency_code(&code) {
                return Err(FxError::InvalidTable(format!(
                    "rate currency '{raw_code}' must be a 3-letter code"
                )));
            }
            let text = match raw_rate {
                Value::Number(n) => n.to_string(),
                Value::String(s) => s.clone(),
                _ => {
                    return Err(FxError::InvalidTable(format!(
                        "rate for '{raw_code}' must be a number or decimal string"
                    )))
                }
            };
            let nanos = parse_rate_to_nanos(&text).ok_or_else(|| {
                FxError::InvalidTable(format!("rate for '{raw_code}' is invalid: '{text}'"))
            })?;
            rates.insert(code, nanos);
        }
        rates.entry(base.clone()).or_insert(NANO_SCALE);
        let as_of = obj.get("as_of").and_then(Value::as_str).map(str::to_string);
        let source = obj
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok(Self {
            base,
            rates,
            as_of,
            source,
        })
    }

    /// Parse a rate table from JSON text.
    pub fn from_json_str(text: &str) -> Result<Self, FxError> {
        let value: Value = serde_json::from_str(text)
            .map_err(|e| FxError::InvalidTable(format!("invalid JSON: {e}")))?;
        Self::from_json_value(&value)
    }

    /// Render the table as JSON with decimal-string rates (lossless).
    pub fn to_json_value(&self) -> Value {
        let mut rates = serde_json::Map::new();
        for (code, nanos) in &self.rates {
            rates.insert(code.clone(), Value::String(format_rate_nanos(*nanos)));
        }
        let mut obj = serde_json::Map::new();
        obj.insert("base".into(), Value::String(self.base.clone()));
        obj.insert("rates".into(), Value::Object(rates));
        if let Some(as_of) = &self.as_of {
            obj.insert("as_of".into(), Value::String(as_of.clone()));
        }
        if let Some(source) = &self.source {
            obj.insert("source".into(), Value::String(source.clone()));
        }
        Value::Object(obj)
    }

    /// Load the table from an explicit path.
    pub fn load_from(path: &Path) -> Result<Self, FxError> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                FxError::NotFound(path.display().to_string())
            } else {
                FxError::Io {
                    path: path.display().to_string(),
                    message: e.to_string(),
                }
            }
        })?;
        Self::from_json_str(&text)
    }

    /// Load the default table (`$UMR_FX_RATES`, else `~/.config/umr/fx-rates.json`).
    pub fn load_default() -> Result<Self, FxError> {
        let path = default_fx_rates_path().ok_or_else(|| {
            FxError::InvalidTable(
                "could not resolve a home directory for ~/.config/umr/fx-rates.json".to_string(),
            )
        })?;
        Self::load_from(&path)
    }

    /// Nano-units of `currency` per 1 unit of `base`.
    pub fn rate_per_base(&self, currency: &str) -> Option<i64> {
        let code = normalize_currency_key(Some(currency));
        if code == self.base {
            return Some(self.rates.get(&code).copied().unwrap_or(NANO_SCALE));
        }
        self.rates.get(&code).copied()
    }

    /// Convert one amount into `target` using the table.
    pub fn convert(
        &self,
        amount: &CurrencyAmount,
        target: &str,
    ) -> Result<CurrencyAmount, FxError> {
        let target_code = normalize_currency_key(Some(target));
        if target_code == UNSPECIFIED_CURRENCY || !is_currency_code(&target_code) {
            return Err(FxError::InvalidTable(format!(
                "target currency '{target}' must be a 3-letter code"
            )));
        }
        let source = normalize_currency_key(Some(&amount.currency));
        if source == UNSPECIFIED_CURRENCY {
            return Err(FxError::UnspecifiedCurrency(source));
        }
        let target_rate = self
            .rate_per_base(&target_code)
            .ok_or_else(|| FxError::MissingRate {
                currency: target_code.clone(),
                base: self.base.clone(),
            })?;
        if source == target_code {
            return Ok(CurrencyAmount::new(target_code, amount.nanos));
        }
        let source_rate = self
            .rate_per_base(&source)
            .ok_or_else(|| FxError::MissingRate {
                currency: source.clone(),
                base: self.base.clone(),
            })?;
        let nanos = mul_div_round(
            amount.nanos as i128,
            target_rate as i128,
            source_rate as i128,
        );
        Ok(CurrencyAmount::new(target_code, nanos))
    }

    /// Convert a per-currency total map into `target`, collecting buckets that
    /// have no rate (or are `unspecified`) under `unconverted`.
    pub fn convert_totals(
        &self,
        totals: &CurrencyTotals,
        target: &str,
    ) -> Result<CurrencyConversion, FxError> {
        let target_code = normalize_currency_key(Some(target));
        if target_code == UNSPECIFIED_CURRENCY || !is_currency_code(&target_code) {
            return Err(FxError::InvalidTable(format!(
                "target currency '{target}' must be a 3-letter code"
            )));
        }
        if self.rate_per_base(&target_code).is_none() {
            return Err(FxError::MissingRate {
                currency: target_code.clone(),
                base: self.base.clone(),
            });
        }
        let mut total_nanos: i64 = 0;
        let mut unconverted = Vec::new();
        for (currency, amount) in &totals.by_currency {
            match self.convert(amount, &target_code) {
                Ok(converted) => {
                    total_nanos = total_nanos.saturating_add(converted.nanos);
                }
                Err(FxError::MissingRate { .. }) | Err(FxError::UnspecifiedCurrency(_)) => {
                    unconverted.push(CurrencyAmount::new(currency.clone(), amount.nanos));
                }
                Err(other) => return Err(other),
            }
        }
        Ok(CurrencyConversion {
            target: target_code.clone(),
            base: self.base.clone(),
            as_of: self.as_of.clone(),
            source: self.source.clone(),
            total: CurrencyAmount::new(target_code, total_nanos),
            unconverted,
        })
    }
}

/// Default FX rate table path: `$UMR_FX_RATES` when set, otherwise
/// `$HOME/.config/umr/fx-rates.json`.
pub fn default_fx_rates_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("UMR_FX_RATES") {
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".config/umr/fx-rates.json"))
}

/// `true` when `code` is a 3-letter ASCII currency code.
fn is_currency_code(code: &str) -> bool {
    code.len() == 3 && code.chars().all(|c| c.is_ascii_alphabetic())
}

/// Parse a positive decimal rate into nano-units (1.0 → 1e9).
fn parse_rate_to_nanos(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let body = trimmed.strip_prefix('+').unwrap_or(trimmed);
    let mut parts = body.splitn(2, '.');
    let int_part = parts.next().unwrap_or("");
    let frac_part = parts.next().unwrap_or("");
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    if !int_part.chars().all(|c| c.is_ascii_digit())
        || !frac_part.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let int_val: i64 = if int_part.is_empty() {
        0
    } else {
        int_part.parse().ok()?
    };
    let mut frac = frac_part.chars().take(9).collect::<String>();
    while frac.len() < 9 {
        frac.push('0');
    }
    let frac_val: i64 = if frac.is_empty() {
        0
    } else {
        frac.parse().ok()?
    };
    let nanos = int_val.checked_mul(NANO_SCALE)?.checked_add(frac_val)?;
    if nanos <= 0 {
        return None;
    }
    Some(nanos)
}

/// Format nano-unit rates as a trimmed decimal string (`920_000_000` → `0.92`).
fn format_rate_nanos(nanos: i64) -> String {
    let sign = if nanos < 0 { "-" } else { "" };
    let abs = nanos.unsigned_abs();
    let whole = abs / NANO_SCALE as u64;
    let frac = abs % NANO_SCALE as u64;
    if frac == 0 {
        format!("{sign}{whole}")
    } else {
        let frac_str = format!("{frac:09}");
        format!("{sign}{whole}.{}", frac_str.trim_end_matches('0'))
    }
}

/// Multiply `value` by `numerator` and divide by `denominator`, rounding half
/// away from zero. `denominator` must be non-zero.
fn mul_div_round(value: i128, numerator: i128, denominator: i128) -> i64 {
    let negative = (value < 0) ^ (numerator < 0) ^ (denominator < 0);
    let v = value.unsigned_abs();
    let n = numerator.unsigned_abs();
    let d = denominator.unsigned_abs();
    if d == 0 {
        return 0;
    }
    let result = (v * n + d / 2) / d;
    let signed = if negative {
        -(result as i128)
    } else {
        result as i128
    };
    signed.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table() -> FxTable {
        FxTable::from_json_str(
            r#"{
                "base": "USD",
                "as_of": "2026-01-15",
                "source": "manual",
                "rates": {"USD": 1, "EUR": "0.92", "GBP": 0.79}
            }"#,
        )
        .expect("table")
    }

    #[test]
    fn parses_numbers_and_decimal_strings_precisely() {
        let t = table();
        assert_eq!(t.base, "USD");
        assert_eq!(t.rates["USD"], NANO_SCALE);
        assert_eq!(t.rates["EUR"], 920_000_000);
        assert_eq!(t.rates["GBP"], 790_000_000);
        assert_eq!(t.as_of.as_deref(), Some("2026-01-15"));
        assert_eq!(t.source.as_deref(), Some("manual"));
    }

    #[test]
    fn format_and_parse_are_round_trip() {
        for text in ["1", "0.92", "0.000001", "1234.5"] {
            let nanos = parse_rate_to_nanos(text).expect(text);
            assert_eq!(format_rate_nanos(nanos), text);
        }
        assert_eq!(format_rate_nanos(1_000_000_000), "1");
        assert_eq!(format_rate_nanos(920_000_000), "0.92");
        assert!(parse_rate_to_nanos("0").is_none());
        assert!(parse_rate_to_nanos("-1").is_none());
        assert!(parse_rate_to_nanos("abc").is_none());
    }

    #[test]
    fn json_round_trip_preserves_rates() {
        let t = table();
        let reparsed = FxTable::from_json_value(&t.to_json_value()).expect("reparse");
        assert_eq!(reparsed, t);
    }

    #[test]
    fn converts_usd_to_eur_and_back() {
        let t = table();
        // 100 USD = 92 EUR
        let eur = t
            .convert(&CurrencyAmount::new("USD", 100 * NANO_SCALE), "EUR")
            .unwrap();
        assert_eq!(eur.currency, "EUR");
        assert_eq!(eur.nanos, 92 * NANO_SCALE);
        // 92 EUR back to USD
        let usd = t.convert(&eur, "USD").unwrap();
        assert_eq!(usd.currency, "USD");
        assert_eq!(usd.nanos, 100 * NANO_SCALE);
        // identity conversion
        let same = t.convert(&eur, "eur").unwrap();
        assert_eq!(same, eur);
    }

    #[test]
    fn unknown_currency_and_unspecified_are_errors() {
        let t = table();
        let err = t
            .convert(&CurrencyAmount::new("JPY", NANO_SCALE), "USD")
            .unwrap_err();
        assert!(matches!(err, FxError::MissingRate { .. }));
        let err = t
            .convert(&CurrencyAmount::new("BTC", NANO_SCALE), "USD")
            .unwrap_err();
        assert!(matches!(err, FxError::MissingRate { .. }));
        let err = t
            .convert(&CurrencyAmount::new("unspecified", NANO_SCALE), "USD")
            .unwrap_err();
        assert!(matches!(err, FxError::UnspecifiedCurrency(_)));
        let err = t
            .convert(&CurrencyAmount::new("USD", NANO_SCALE), "JPY")
            .unwrap_err();
        assert!(matches!(err, FxError::MissingRate { .. }));
    }

    #[test]
    fn convert_totals_reports_unconverted_buckets() {
        let t = table();
        let mut totals = CurrencyTotals::new();
        totals.add_nanos(Some("USD"), 10 * NANO_SCALE);
        totals.add_nanos(Some("EUR"), 10 * NANO_SCALE);
        totals.add_nanos(Some("JPY"), 500 * NANO_SCALE);
        totals.add_nanos(None, 7 * NANO_SCALE);
        let conv = t.convert_totals(&totals, "USD").unwrap();
        assert_eq!(conv.target, "USD");
        assert_eq!(conv.base, "USD");
        // 10 USD + 10 EUR (= 10/0.92 USD ≈ 10.869565217 USD)
        let expected = 10 * NANO_SCALE
            + mul_div_round(10 * NANO_SCALE as i128, NANO_SCALE as i128, 920_000_000);
        assert_eq!(conv.total.nanos, expected);
        let skipped: Vec<&str> = conv
            .unconverted
            .iter()
            .map(|a| a.currency.as_str())
            .collect();
        assert_eq!(skipped, vec!["JPY", "unspecified"]);
        // target without a rate fails outright
        assert!(matches!(
            t.convert_totals(&totals, "CAD").unwrap_err(),
            FxError::MissingRate { .. }
        ));
    }

    #[test]
    fn missing_base_rate_defaults_to_one() {
        let t = FxTable::from_json_str(r#"{"base":"USD","rates":{"EUR":0.9}}"#).unwrap();
        assert_eq!(t.rates["USD"], NANO_SCALE);
        let eur = t
            .convert(&CurrencyAmount::new("USD", NANO_SCALE), "EUR")
            .unwrap();
        assert_eq!(eur.nanos, 900_000_000);
    }

    #[test]
    fn invalid_tables_are_rejected() {
        assert!(matches!(
            FxTable::from_json_str("not json").unwrap_err(),
            FxError::InvalidTable(_)
        ));
        assert!(matches!(
            FxTable::from_json_str(r#"{"base":"USD","rates":{}}"#).unwrap_err(),
            FxError::InvalidTable(_)
        ));
        assert!(matches!(
            FxTable::from_json_str(r#"{"base":"US","rates":{"USD":1}}"#).unwrap_err(),
            FxError::InvalidTable(_)
        ));
        assert!(matches!(
            FxTable::from_json_str(r#"{"base":"USD","rates":{"EUR":0}}"#).unwrap_err(),
            FxError::InvalidTable(_)
        ));
        assert!(matches!(
            FxTable::from_json_str(r#"{"base":"USD","rates":{"EUR":true}}"#).unwrap_err(),
            FxError::InvalidTable(_)
        ));
    }

    #[test]
    fn load_from_missing_file_is_not_found() {
        let path = std::env::temp_dir().join(format!(
            "umr-fx-missing-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        assert!(matches!(
            FxTable::load_from(&path).unwrap_err(),
            FxError::NotFound(_)
        ));
    }
}
