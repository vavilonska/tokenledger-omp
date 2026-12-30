//! The main ChatGPT account is also the workspace pool sent in ChatGPT-Account-Id.
//! Source times and reset generations are UTC milliseconds, not poll buckets.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::{
    models::{SubscriptionEstimate, SubscriptionInterval},
    providers::omp_usage::QuotaCycleAnchor,
};

mod coverage;
mod history;
mod journal;
pub(super) use coverage::wham_loss;
pub(super) use history::project_history;
pub(crate) use journal::initialize;
#[cfg(test)]
pub(super) use journal::observe;
pub(super) use journal::observe_from;
#[cfg(test)]
mod tests;

const WEEK: i64 = 604_800_000;
const GUARD: i64 = 600_000;
const POLL_GAP: i64 = 330_000;
/// Tolerate small server/OMP rounding drift in reset_at (e.g. 1s-5s) without
/// splitting a cycle or triggering a false quota reading conflict.
pub(super) const RESET_JITTER_MS: i64 = 15_000;
/// An unclosed local turn older than this is treated as abandoned (e.g. Ctrl+C
/// or closed terminal) rather than an active in-flight request blocking coverage.
pub(in crate::providers) const STALE_OPEN_MS: i64 = 2 * 60 * 60 * 1000;
/// Tolerate minor server-side percentage wobbles (e.g. 21% -> 20%) without
/// flagging a fatal quota reading conflict.
const PERCENT_WOBBLE_PP: f64 = 2.0;
// Arithmetic noise in fraction * 100 is not a metering event. Never use
// this tolerance for exhaustion, explicit zero, or the display threshold.
const PP_EPSILON: f64 = 1e-9;
fn equal_percent(a: f64, b: f64) -> bool {
    a == b || (a > 0. && b > 0. && a < 100. && b < 100. && (a - b).abs() <= PP_EPSILON)
}

fn progress_conflict((last, prior): (i64, f64), at: i64, percent: f64) -> bool {
    (last == at && (prior - percent).abs() > PERCENT_WOBBLE_PP)
        || prior - percent > PERCENT_WOBBLE_PP
}

// No device-labelled multi-rate validation yet. Retain the candidate in the
// journal for replay, never present a shadow deduction as a measured debit.
const SHADOW: bool = true;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub(crate) struct Point {
    pub at_ms: i64,
    pub reset_ms: i64,
    pub percent: f64,
}

impl Point {
    fn valid(self, now: i64) -> bool {
        self.at_ms > 0
            && self.at_ms <= now
            && self.reset_ms > self.at_ms
            && self.reset_ms - self.at_ms <= WEEK + RESET_JITTER_MS
            && (0.0..=100.0).contains(&self.percent)
            && DateTime::from_timestamp_millis(self.reset_ms).is_some()
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Evidence {
    pub points: Vec<Point>,
    pub activity: Vec<(i64, i64)>,
    /// Old open starts with recent metering on the same source and turn.
    /// This can delay abandonment, never establish a completion.
    pub active_open: std::collections::HashSet<i64>,
    /// Explicitly linked request intervals only: start, end (MAX if open),
    /// and a non-sensitive session/request digest. Times alone prove no link.
    pub links: Vec<(i64, i64, String)>,
    /// Disproved intervals are not a failure of the entire current poll.
    /// They remain vetoes even after the original files disappear.
    pub conflicts: Vec<(i64, i64)>,
    pub complete: bool,
}

pub(super) struct Scan<'a> {
    pub now: i64,
    pub live: &'a [Point],
    pub codex: &'a Evidence,
    pub omp: &'a Evidence,
    pub pi: &'a Evidence,
}

#[derive(Default)]
pub(super) struct Timeline {
    pub anchors: Vec<QuotaCycleAnchor>,
    pub current_reset: Option<i64>,
    pub estimates: BTreeMap<i64, Assessment>,
    // Derived from receipts, not persisted as facts: late evidence may revoke either.
    pub idle_resets: BTreeSet<i64>,
    pub echoes: BTreeSet<(i64, i64)>,
}

impl Timeline {
    fn ignored(&self, reset: i64, at: i64) -> bool {
        self.idle_resets.contains(&reset) || self.echoes.contains(&(reset, at))
    }
}

pub(super) struct Assessment {
    pub cutoff: i64,
    pub external: Option<f64>,
    pub reason: Option<&'static str>,
    pub interval_start: Option<Point>,
    /// True when projecting directly from recorded local usage vs shared progress
    /// without claiming verified exclusive local attribution.
    pub reference: bool,
}

pub(super) fn project(
    cost: Option<f64>,
    p: Option<f64>,
    pricing_complete: bool,
    assessment: Option<&Assessment>,
    cutoff: i64,
    boundary_conflict: bool,
    interval_cost: Option<f64>,
) -> SubscriptionEstimate {
    let c = cost.map(|usd| usd * 25.0).filter(|c| c.is_finite());
    let coverage_reason = if boundary_conflict {
        Some("conflict")
    } else if let Some(state) = assessment {
        state.reason
    } else {
        Some("incompleteCoverage")
    };
    let external = assessment.and_then(|state| state.external).filter(|e| {
        coverage_reason.is_none()
            && e.is_finite()
            && *e >= 0.0
            && p.is_some_and(|p| *e <= p && p <= 100.0)
    });
    let denominator = p.zip(external).map(|(used, e)| used - e);
    // A mid-week baseline or local-records reference gives no evidence about
    // the external share of the full week. Keep both attribution fields empty.
    let reference = assessment.is_some_and(|state| state.reference);
    let start = assessment
        .and_then(|state| state.interval_start)
        .filter(|_| coverage_reason.is_none());
    let interval = start
        .zip(interval_cost)
        .map(|(start, cost)| SubscriptionInterval {
            start_ms: start.at_ms,
            start_percent: start.percent,
            local_credits: cost * 25.0,
        });
    let (amount, progress) = match &interval {
        Some(slice) => (
            Some(slice.local_credits),
            p.map(|p| p - slice.start_percent),
        ),
        None if reference => (c, p),
        None => (c, denominator),
    };
    // pricing_complete describes the cumulative subtotal shown on the row.
    // An unpriced request before the slice cannot make the slice partial.
    let priced = if start.is_some() && !reference {
        interval.is_some()
    } else {
        pricing_complete
    };
    let reason = if !priced {
        Some("incompletePricing")
    } else if let Some(reason) = coverage_reason {
        Some(reason)
    } else if !reference && external.is_none() && interval.is_none() {
        Some("incompleteCoverage")
    } else if !amount.is_some_and(|a| a.is_finite() && a > 0.0) {
        Some("noUsage")
    } else if !progress.is_some_and(|d| d >= 5.0) {
        Some("lowDenominator")
    } else {
        None
    };
    let weekly_credits = amount
        .zip(progress)
        .filter(|_| reason.is_none())
        .map(|(amount, d)| amount * (100.0 / d))
        .filter(|q| q.is_finite());
    SubscriptionEstimate {
        local_credits: c,
        shared_used_percent: p,
        suspected_external_pp: external,
        denominator_percent: denominator,
        weekly_credits,
        coverage_complete: !reference && (external.is_some() || interval.is_some()),
        reference: reference && weekly_credits.is_some(),
        interval: interval.filter(|_| weekly_credits.is_some()),
        pricing_complete,
        hidden_reason: reason.map(str::to_owned),
        algorithm_version: (if SHADOW {
            "silent-v3-shadow"
        } else {
            "silent-v3"
        })
        .to_owned(),
        cutoff_ms: assessment.map_or(cutoff, |s| s.cutoff.min(cutoff)),
    }
}

#[derive(Debug, Clone, Copy)]
struct Reading {
    at: i64,
    value: f64,
    sources: u8,
    conflict: bool,
}

// Closed activity ranges, including in-flight requests. A prefix maximum
// makes both late overlaps and long-running requests visible in logarithmic time.
struct Activity(Vec<(i64, i64)>);
impl Activity {
    fn crosses(&self, at: i64) -> bool {
        let n = self.0.partition_point(|&(start, _)| start <= at);
        n > 0 && self.0[n - 1].1 > at
    }

    fn new(mut ranges: Vec<(i64, i64)>) -> Self {
        let mut through = i64::MIN;
        for (_, end) in &mut ranges {
            through = through.max(*end);
            *end = through;
        }
        Self(ranges)
    }

    fn overlaps(&self, from: i64, to: i64) -> bool {
        let n = self.0.partition_point(|&(start, _)| start <= to);
        n != 0 && self.0[n - 1].1 >= from
    }
}

#[derive(Debug, Default)]
struct Step {
    high: f64,
    candidate: f64,
    issue: Option<&'static str>,
}

struct Gate {
    activity: Activity,
    conflicts: Activity,
    through: Option<i64>,
    gaps: coverage::Gaps,
}

impl Gate {
    /// Only a complete, endpoint-matched auxiliary trace may subdivide a
    /// server interval. All traces contribute to the same ordered partition.
    fn evaluate(&self, points: &[Reading], high: f64, exhausted: Option<i64>) -> Step {
        let first = points[0];
        let last = points[points.len() - 1];
        let mut step = Step {
            high: high.max(last.value),
            ..Step::default()
        };
        if points.iter().any(|p| p.conflict)
            || points
                .windows(2)
                .any(|w| w[0].value - w[1].value > PERCENT_WOBBLE_PP)
        {
            step.issue = Some("conflict");
            return step;
        }
        let disputed_log = self.conflicts.overlaps(first.at - GUARD, last.at + GUARD);
        let common = first.sources & last.sources;
        let mut a = first;
        let mut level = high;
        for &b in points[1..].iter().filter(|r| r.sources & common != 0) {
            if b.value > level && !equal_percent(b.value, level) {
                let delta = b.value - level;
                let end = exhausted
                    .filter(|_| b.value >= 100.0)
                    .map_or(b.at, |t| t.min(b.at));
                let local = self.activity.overlaps(a.at + 1, end);
                if b.value >= 100.0
                    && (end <= a.at
                        || end - a.at > POLL_GAP
                        || !local
                        || self.activity.crosses(end)
                        || self.activity.overlaps(end + 1, (end + GUARD).max(b.at)))
                {
                    step.issue = Some("exhaustionBoundary");
                } else if disputed_log {
                    step.issue = Some("mixed");
                } else if local {
                    if b.at - a.at > POLL_GAP {
                        step.issue = Some("mixed");
                    }
                } else if self.activity.overlaps(a.at - GUARD, b.at + GUARD) {
                    step.issue = Some("mixed");
                } else if self.through.is_none_or(|t| t < b.at + GUARD) {
                    step.issue.get_or_insert("pending");
                } else {
                    step.candidate += delta;
                }
                level = b.value;
            }
            a = b;
        }
        if self.gaps.overlaps(first.at - GUARD, last.at + GUARD) {
            step.candidate = 0.0;
            step.issue.get_or_insert("incompleteCoverage");
        }
        step
    }
}

fn anchor(reset: i64, percent: f64, exhausted: Option<i64>) -> Option<QuotaCycleAnchor> {
    Some(QuotaCycleAnchor {
        started_at: DateTime::<Utc>::from_timestamp_millis(reset - WEEK)?,
        scheduled_reset_at: DateTime::from_timestamp_millis(reset)?,
        used_percent: percent,
        exhausted_at: exhausted.and_then(DateTime::from_timestamp_millis),
    })
}
