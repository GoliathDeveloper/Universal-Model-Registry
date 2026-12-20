//! Per-currency money types. Amounts are integer nano-units; currencies are
//! never converted (no FX) and totals are always maps keyed by currency.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::{Add, AddAssign};

/// Bucket key used when a cost has no currency (never silently assumed USD).
pub const UNSPECIFIED_CURRENCY: &str = "unspecified";

/// A monetary amount in integer nano-units of one currency.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct CurrencyAmount {
    pub currency: String,
    pub nanos: i64,
}

impl CurrencyAmount {
    pub fn new(currency: impl Into<String>, nanos: i64) -> Self {
        let currency = currency.into();
        Self {
            currency: normalize_currency_key(Some(&currency)),
            nanos,
        }
    }

    /// Build from an optional event currency: `None`/blank lands in the
    /// `unspecified` bucket, never USD.
    pub fn from_optional_currency(currency: Option<&str>, nanos: i64) -> Self {
        Self {
            currency: normalize_currency_key(currency),
            nanos,
        }
    }
}

impl Add for CurrencyAmount {
    type Output = CurrencyAmount;

    fn add(self, rhs: CurrencyAmount) -> CurrencyAmount {
        debug_assert_eq!(
            self.currency, rhs.currency,
            "currency mismatch must not be mixed"
        );
        CurrencyAmount {
            currency: self.currency,
            nanos: self.nanos.saturating_add(rhs.nanos),
        }
    }
}

/// Normalise a currency key for totals/buckets: `None`/blank -> `unspecified`,
/// otherwise trimmed uppercase. This is a bucket key only, not FX conversion.
pub fn normalize_currency_key(currency: Option<&str>) -> String {
    match currency.map(str::trim) {
        None | Some("") => UNSPECIFIED_CURRENCY.to_string(),
        Some(c) if c.eq_ignore_ascii_case(UNSPECIFIED_CURRENCY) => UNSPECIFIED_CURRENCY.to_string(),
        Some(c) => c.to_ascii_uppercase(),
    }
}

/// Per-currency totals map; currencies are kept strictly separate.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CurrencyTotals {
    #[serde(default)]
    pub by_currency: BTreeMap<String, CurrencyAmount>,
}

impl CurrencyTotals {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a nano amount under an optional currency (`None` -> `unspecified`).
    pub fn add_nanos(&mut self, currency: Option<&str>, nanos: i64) {
        let key = normalize_currency_key(currency);
        let entry = self
            .by_currency
            .entry(key.clone())
            .or_insert_with(|| CurrencyAmount {
                currency: key,
                nanos: 0,
            });
        entry.nanos += nanos;
    }

    pub fn add_amount(&mut self, amount: &CurrencyAmount) {
        let key = normalize_currency_key(Some(&amount.currency));
        let entry = self
            .by_currency
            .entry(key.clone())
            .or_insert_with(|| CurrencyAmount {
                currency: key,
                nanos: 0,
            });
        entry.nanos += amount.nanos;
    }

    pub fn merge(&mut self, other: &CurrencyTotals) {
        for amount in other.by_currency.values() {
            self.add_amount(amount);
        }
    }

    pub fn get(&self, currency: &str) -> Option<&CurrencyAmount> {
        self.by_currency
            .get(&normalize_currency_key(Some(currency)))
    }

    pub fn is_empty(&self) -> bool {
        self.by_currency.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &CurrencyAmount)> {
        self.by_currency.iter()
    }

    /// `true` only when both totals contain exactly the same currency keys and
    /// matching amounts (comparisons never cross currencies).
    pub fn equals(&self, other: &CurrencyTotals) -> bool {
        self == other
    }
}

impl AddAssign for CurrencyTotals {
    fn add_assign(&mut self, rhs: CurrencyTotals) {
        self.merge(&rhs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn currencies_stay_separate_and_unspecified_is_not_usd() {
        let mut totals = CurrencyTotals::new();
        totals.add_nanos(Some("USD"), 1_000_000_000);
        totals.add_nanos(Some("EUR"), 2_000_000_000);
        totals.add_nanos(None, 500);
        totals.add_nanos(Some("USD"), 250);
        assert_eq!(totals.get("USD").unwrap().nanos, 1_000_000_250);
        assert_eq!(totals.get("EUR").unwrap().nanos, 2_000_000_000);
        assert_eq!(totals.get("unspecified").unwrap().nanos, 500);
        assert!(totals.get("USD").unwrap().nanos != totals.get("EUR").unwrap().nanos);
        assert_eq!(totals.by_currency.len(), 3);
        assert!(CurrencyTotals::new().is_empty());
    }

    #[test]
    fn currency_amount_roundtrip() {
        let amount = CurrencyAmount::new("usd", 123);
        assert_eq!(amount.currency, "USD");
        assert_eq!(amount.nanos, 123);
        let back: CurrencyAmount =
            serde_json::from_value(serde_json::to_value(&amount).unwrap()).unwrap();
        assert_eq!(back, amount);
        let mut totals = CurrencyTotals::new();
        totals.add_amount(&amount);
        let back: CurrencyTotals =
            serde_json::from_value(serde_json::to_value(&totals).unwrap()).unwrap();
        assert_eq!(back, totals);
    }

    #[test]
    fn unspecified_bucket_maps_none_and_blank() {
        assert_eq!(normalize_currency_key(None), UNSPECIFIED_CURRENCY);
        assert_eq!(normalize_currency_key(Some("  ")), UNSPECIFIED_CURRENCY);
        assert_eq!(normalize_currency_key(Some("usd")), "USD");
    }
}
