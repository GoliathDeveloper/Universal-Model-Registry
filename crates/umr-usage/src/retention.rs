//! Retention policy and prune report counts.

use crate::event::{format_rfc3339_utc, parse_rfc3339_utc_epoch_secs};
use serde::{Deserialize, Serialize};

/// Retention policy evaluated against an explicit reference time (deterministic
/// for tests; callers pass `now_rfc3339_utc()` in production).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Reference "now" timestamp (RFC3339 UTC).
    pub now: String,
    /// Retention in days for raw event rows; `None` = keep forever.
    pub retention_days: Option<u32>,
    /// Retention for allowance snapshots; `None` = keep forever.
    pub snapshot_retention_days: Option<u32>,
}

impl RetentionPolicy {
    pub fn new(
        now: impl Into<String>,
        retention_days: Option<u32>,
        snapshot_retention_days: Option<u32>,
    ) -> Self {
        Self {
            now: now.into(),
            retention_days,
            snapshot_retention_days,
        }
    }

    /// `true` when `now` is a valid RFC3339 timestamp.
    pub fn validate(&self) -> Result<(), String> {
        if parse_rfc3339_utc_epoch_secs(&self.now).is_none() {
            return Err(format!(
                "retention policy now must be an RFC3339 UTC timestamp, got {:?}",
                self.now
            ));
        }
        Ok(())
    }

    /// Cutoff timestamp before which events are pruned, if retention is set.
    pub fn event_cutoff(&self) -> Option<String> {
        cutoff_for_days(&self.now, self.retention_days?)
    }

    /// Cutoff timestamp before which snapshots are pruned, if set.
    pub fn snapshot_cutoff(&self) -> Option<String> {
        cutoff_for_days(&self.now, self.snapshot_retention_days?)
    }

    /// Cutoff timestamp for adapter events (shares the event retention).
    pub fn adapter_event_cutoff(&self) -> Option<String> {
        self.event_cutoff()
    }

    /// Cutoff for OpenRouter generation links (shares the event retention;
    /// links age by `last_synced_at`).
    pub fn openrouter_generation_link_cutoff(&self) -> Option<String> {
        self.event_cutoff()
    }

    /// Cutoff date (`YYYY-MM-DD`) for OpenRouter daily activity aggregates;
    /// aggregate rows share the event retention and age by `activity_date`.
    pub fn openrouter_activity_cutoff_date(&self) -> Option<String> {
        let cutoff = self.event_cutoff()?;
        cutoff.get(..10).map(str::to_string)
    }

    /// Cutoff for OpenRouter credits snapshots (shares allowance snapshot
    /// retention; ages by `observed_at`).
    pub fn openrouter_credits_cutoff(&self) -> Option<String> {
        self.snapshot_cutoff()
    }

    /// Cutoff for OpenRouter key snapshots (shares allowance snapshot
    /// retention; ages by `observed_at`).
    pub fn openrouter_key_snapshot_cutoff(&self) -> Option<String> {
        self.snapshot_cutoff()
    }
}

/// Compute `now - days*86400` formatted as canonical RFC3339 UTC.
pub fn cutoff_for_days(now: &str, days: u32) -> Option<String> {
    let now_secs = parse_rfc3339_utc_epoch_secs(now)?;
    let delta = i64::from(days).checked_mul(86_400)?;
    now_secs.checked_sub(delta).map(format_rfc3339_utc)
}

/// Counts returned by a prune operation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PruneReport {
    #[serde(default)]
    pub events_pruned: usize,
    #[serde(default)]
    pub snapshots_pruned: usize,
    #[serde(default)]
    pub adapter_events_pruned: usize,
    /// Aged OpenRouter generation links removed (event retention).
    #[serde(default)]
    pub openrouter_generation_links_pruned: usize,
    /// Aged OpenRouter daily activity aggregate rows removed (event retention).
    #[serde(default)]
    pub openrouter_activity_aggregates_pruned: usize,
    /// Aged OpenRouter credits snapshots removed (snapshot retention).
    #[serde(default)]
    pub openrouter_credits_snapshots_pruned: usize,
    /// Aged OpenRouter key snapshots removed (snapshot retention).
    #[serde(default)]
    pub openrouter_key_snapshots_pruned: usize,
    /// OpenRouter credit purchases are financial records and are retained by
    /// default; this counter is always present for a per-table report.
    #[serde(default)]
    pub openrouter_credit_purchases_pruned: usize,
}

impl PruneReport {
    pub fn total_pruned(&self) -> usize {
        self.events_pruned
            + self.snapshots_pruned
            + self.adapter_events_pruned
            + self.openrouter_generation_links_pruned
            + self.openrouter_activity_aggregates_pruned
            + self.openrouter_credits_snapshots_pruned
            + self.openrouter_key_snapshots_pruned
            + self.openrouter_credit_purchases_pruned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_cutoffs_are_computed_in_utc() {
        let policy = RetentionPolicy::new("2026-12-20T10:00:00Z", Some(30), Some(365));
        assert_eq!(
            policy.event_cutoff().as_deref(),
            Some("2026-11-20T10:00:00Z")
        );
        assert_eq!(
            policy.snapshot_cutoff().as_deref(),
            Some("2025-12-20T10:00:00Z")
        );
        let keep = RetentionPolicy::new("2026-12-20T10:00:00Z", None, None);
        assert!(keep.event_cutoff().is_none());
        assert!(keep.snapshot_cutoff().is_none());
        assert!(policy.validate().is_ok());
        assert!(RetentionPolicy::new("bad", Some(1), None)
            .validate()
            .is_err());
    }

    #[test]
    fn prune_report_total() {
        let report = PruneReport {
            events_pruned: 2,
            snapshots_pruned: 3,
            adapter_events_pruned: 1,
            openrouter_generation_links_pruned: 1,
            openrouter_activity_aggregates_pruned: 2,
            openrouter_credits_snapshots_pruned: 1,
            openrouter_key_snapshots_pruned: 1,
            openrouter_credit_purchases_pruned: 0,
        };
        assert_eq!(report.total_pruned(), 11);
        let default = PruneReport::default();
        assert_eq!(default.total_pruned(), 0);
    }

    #[test]
    fn openrouter_cutoffs_share_event_and_snapshot_retention() {
        let policy = RetentionPolicy::new("2026-12-20T10:00:00Z", Some(30), Some(365));
        assert_eq!(
            policy.openrouter_generation_link_cutoff().as_deref(),
            Some("2026-11-20T10:00:00Z")
        );
        assert_eq!(
            policy.openrouter_activity_cutoff_date().as_deref(),
            Some("2026-11-20")
        );
        assert_eq!(
            policy.openrouter_credits_cutoff().as_deref(),
            Some("2025-12-20T10:00:00Z")
        );
        assert_eq!(
            policy.openrouter_key_snapshot_cutoff().as_deref(),
            Some("2025-12-20T10:00:00Z")
        );
        let keep = RetentionPolicy::new("2026-12-20T10:00:00Z", None, None);
        assert!(keep.openrouter_generation_link_cutoff().is_none());
        assert!(keep.openrouter_activity_cutoff_date().is_none());
        assert!(keep.openrouter_credits_cutoff().is_none());
        assert!(keep.openrouter_key_snapshot_cutoff().is_none());
    }
}
