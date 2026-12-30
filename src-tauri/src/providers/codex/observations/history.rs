//! Closed-cycle ratios do not attribute activity. Check the receipts independently
//! of strict coverage, including for sealed weeks outside the replay suffix.
use super::{equal_percent, progress_conflict, RESET_JITTER_MS, WEEK};
use crate::models::UsagePeriod;
use crate::storage::{StorageError, StoredResetCycle};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

/// Historical closed cycles can carry up to 5 minutes of pre-0.5.23 anchor
/// clustering drift (ANCHOR_CLUSTER_SECONDS), bounded strictly by `w.end`.
const HISTORY_JITTER_MS: u64 = 5 * 60 * 1000;

// The journal is append-only. Cache both verdicts, never the amount. A late
// reading can contradict any overlapping week, not just its own reset key.
pub(super) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='quota_history_checks')",
        [],
        |r| r.get(0),
    )?;
    let has_version: bool = exists
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('quota_history_checks') WHERE name='rules_version')",
            [],
            |r| r.get(0),
        )?;
    if exists && !has_version {
        // One-time migration from pre-fix strict rules: rebuild historical checks
        // and prune legacy archived-session vetoes and zero-change wham gaps.
        db.execute_batch(
            "DROP TABLE IF EXISTS quota_history_checks;
             DROP TRIGGER IF EXISTS quota_history_changed;
             DELETE FROM quota_vetoes WHERE source='omp_history' AND (first_ms=1 OR last_ms-first_ms>86400000);
             DELETE FROM quota_gaps WHERE source='wham' AND first_used IS NOT NULL AND last_used IS NOT NULL AND abs(first_used-last_used)<=1e-9;
             DELETE FROM quota_steps;",
        )?;
    }
    // Recheck ordered pre-switch repeats as well as isolated server echoes.
    // Rebuild the derived cache and its invalidation trigger, never the journal.
    if exists && has_version {
        let current: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('quota_history_checks')
             WHERE name='rules_version' AND dflt_value='5')",
            [],
            |r| r.get(0),
        )?;
        if !current {
            db.execute_batch(
                "DROP TABLE quota_history_checks;
                 DROP TRIGGER IF EXISTS quota_history_changed;",
            )?;
        }
    }
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS quota_history_checks (
            identity_key TEXT NOT NULL, reset_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL,
            cutoff_ms INTEGER NOT NULL, used_percent REAL NOT NULL, legacy INTEGER NOT NULL,
            valid INTEGER NOT NULL, rules_version INTEGER NOT NULL DEFAULT 5,
            PRIMARY KEY(identity_key,reset_ms)
         ) WITHOUT ROWID;
         CREATE TRIGGER IF NOT EXISTS quota_history_changed AFTER INSERT ON quota_observations BEGIN
            -- Include reset rounding and the ten-minute echo plus one poll
            -- needed to confirm or revoke the previous week's verdict. A
            -- new first receipt can reorder the switch or change its baseline.
            DELETE FROM quota_history_checks WHERE identity_key=NEW.identity_key
                AND reset_ms<=NEW.event_ms+604815000
                AND (NEW.event_ms<=end_ms+930000 OR abs(NEW.reset_ms-reset_ms)<=15000
                     OR (abs(NEW.reset_ms-end_ms-604800000)<=15000 AND NOT EXISTS(
                         SELECT 1 FROM quota_windows w WHERE w.identity_key=NEW.identity_key
                           AND w.reset_ms=NEW.reset_ms AND w.source=NEW.source
                           AND w.first_ms<=NEW.event_ms)));
         END;",
    )
}

#[derive(Clone, Copy, PartialEq)]
struct Window {
    end: i64,
    cutoff: i64,
    percent: f64,
    legacy: bool,
}

fn candidate(
    row: &StoredResetCycle,
    now: DateTime<Utc>,
    legacy: Option<i64>,
) -> Option<(Window, f64)> {
    let cycle = &row.cycle;
    let period = &cycle.usage;
    let estimate = period.subscription_estimate.as_ref()?;
    let end = cycle.ended_at?;
    let reset = cycle.scheduled_reset_at.timestamp_millis();
    let cutoff = estimate.cutoff_ms;
    let percent = estimate.shared_used_percent?;
    let usd = estimate.local_credits? / 25.;
    let billed = period.estimated_cost_usd?;
    let exhausted = row.exhausted_at.map(|t| t.timestamp_millis());
    if row.recovery.boundary_conflict
        || end > now
        || cycle.started_at.timestamp_millis() != reset - WEEK
        || cutoff <= reset - WEEK
        || cutoff > end.timestamp_millis().min(reset)
        || estimate.weekly_credits.is_some()
        || !(5.0..=100.0).contains(&percent)
        || !equal_percent(period.quota_used_percent?, percent)
        || exhausted.is_some_and(|at| at < cutoff)
        || (percent == 100.) != (exhausted == Some(cutoff))
        || !usd.is_finite()
        || usd <= 0.
        || !billed.is_finite()
        || (usd - billed).abs() > usd * 1e-9
    {
        return None;
    }
    let amount = usd * (100. / percent);
    amount.is_finite().then_some((
        Window {
            end: end.timestamp_millis().min(reset),
            cutoff,
            percent,
            legacy: percent == 100. && legacy == Some(cutoff),
        },
        amount,
    ))
}

fn open_partial_reference(row: &StoredResetCycle) -> Option<f64> {
    let cycle = &row.cycle;
    let period = &cycle.usage;
    let estimate = period.subscription_estimate.as_ref()?;
    if cycle.ended_at.is_some()
        || estimate.pricing_complete
        || estimate.weekly_credits.is_some()
        || row.recovery.boundary_conflict
        || estimate.hidden_reason.as_deref() == Some("conflict")
    {
        return None;
    }
    let percent = estimate.shared_used_percent?;
    let usd = estimate.local_credits? / 25.;
    let billed = period.estimated_cost_usd?;
    if !(5.0..=100.0).contains(&percent)
        || !usd.is_finite()
        || usd <= 0.
        || !billed.is_finite()
        || (usd - billed).abs() > usd * 1e-9
    {
        return None;
    }
    let amount = usd * (100. / percent);
    amount.is_finite().then_some(amount)
}

struct Check<'a> {
    window: Window,
    amount: f64,
    usage: &'a mut UsagePeriod,
    previous: Option<(i64, f64)>,
    witnessed: bool,
    conflict: bool,
}

impl Check<'_> {
    fn apply(self, valid: bool) {
        self.usage.reference_limit_usd = valid.then_some(self.amount);
        if valid {
            if let Some(estimate) = self.usage.subscription_estimate.as_mut() {
                if estimate.hidden_reason.as_deref() == Some("conflict") {
                    estimate.hidden_reason = Some(
                        if estimate.pricing_complete {
                            "incompleteCoverage"
                        } else {
                            "incompletePricing"
                        }
                        .to_string(),
                    );
                }
            }
        }
    }

    fn read(&mut self, reset: i64, at: i64, generation: i64, percent: f64, source: &str) {
        let w = self.window;
        let in_cluster = generation.abs_diff(reset) <= HISTORY_JITTER_MS;
        if at >= w.end
            || !in_cluster
            || self
                .previous
                .is_some_and(|p| progress_conflict(p, at, percent))
            || (percent == 100. && at < w.cutoff)
            || (w.percent == 100. && at >= w.cutoff && percent != 100.)
        {
            self.conflict = true;
        }
        self.previous = Some((at, percent));
        // A pre-journal exhaustion can precede the first retained 100%.
        // Require a corroborating plateau and keep the earlier billing cut.
        self.witnessed |= in_cluster
            && matches!(source, "wham" | "omp_history" | "codex_jsonl")
            && (at == w.cutoff || (w.legacy && at > w.cutoff))
            && equal_percent(w.percent, percent);
    }
}

pub(in crate::providers::codex) fn project_history<'a>(
    db: &Connection,
    id: &str,
    now: DateTime<Utc>,
    legacy: &BTreeMap<i64, i64>,
    timeline: &super::Timeline,
    credits: impl Iterator<Item = &'a mut StoredResetCycle>,
) -> Result<(), StorageError> {
    let mut pending = BTreeMap::new();
    for row in credits {
        row.cycle.usage.reference_limit_usd = open_partial_reference(row);
        if row.cycle.usage.reference_limit_usd.is_some() {
            continue;
        }
        let reset = row.cycle.scheduled_reset_at.timestamp_millis();
        if let Some((window, amount)) = candidate(row, now, legacy.get(&reset).copied()) {
            pending.insert(
                reset,
                Check {
                    window,
                    amount,
                    usage: &mut row.cycle.usage,
                    previous: None,
                    witnessed: false,
                    conflict: false,
                },
            );
        }
    }
    if pending.is_empty() || id.is_empty() {
        return Ok(());
    }
    let mut cached = db.prepare(
        "SELECT reset_ms,end_ms,cutoff_ms,used_percent,legacy,valid
         FROM quota_history_checks WHERE identity_key=?1 AND rules_version=5",
    )?;
    let mut rows = cached.query([id])?;
    while let Some(r) = rows.next()? {
        let reset: i64 = r.get(0)?;
        let window = Window {
            end: r.get(1)?,
            cutoff: r.get(2)?,
            percent: r.get(3)?,
            legacy: r.get(4)?,
        };
        if pending.get(&reset).is_some_and(|c| c.window == window) {
            let c = pending.remove(&reset).expect("matched generation");
            c.apply(r.get(5)?);
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    // Batch the initial backfill and any invalidated ranges. Window ends are
    // exclusive, but a return to the same generation after an early reset is
    // itself contradictory, including rounded copies. If a confirmed successor
    // is within the jitter band, assign its own receipts to the nearer anchor.
    let ranges: Vec<_> = pending
        .iter()
        .map(|(&reset, c)| (reset, c.window.end))
        .collect();
    let mut stmt = db.prepare(
        "WITH ranges AS (SELECT value->>0 AS reset, value->>1 AS stop FROM json_each(?2))
         SELECT ranges.reset,q.event_ms,q.reset_ms,q.used_percent,q.source
         FROM ranges CROSS JOIN quota_observations q INDEXED BY quota_generation_time
         WHERE q.identity_key=?1 AND q.event_ms>=ranges.reset-604800000 AND q.event_ms<ranges.reset+?3
           AND (q.event_ms<ranges.stop OR
                (abs(q.reset_ms-ranges.reset)<=?3
                 AND abs(q.reset_ms-ranges.reset)<=abs(q.reset_ms-(ranges.stop+604800000))))
         ORDER BY ranges.reset,q.event_ms",
    )?;
    let mut rows = stmt.query(params![
        id,
        serde_json::to_string(&ranges)?,
        RESET_JITTER_MS
    ])?;
    while let Some(r) = rows.next()? {
        let reset = r.get(0)?;
        let c = pending.get_mut(&reset).expect("requested generation");
        if !c.conflict && !timeline.ignored(r.get(2)?, r.get(1)?) {
            c.read(
                reset,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get_ref(4)?.as_str().unwrap_or_default(),
            );
        }
    }
    let mut save = db.prepare(
        "INSERT OR REPLACE INTO quota_history_checks
         (identity_key,reset_ms,end_ms,cutoff_ms,used_percent,legacy,valid,rules_version)
         VALUES(?1,?2,?3,?4,?5,?6,?7,5)",
    )?;
    for (reset, c) in pending {
        let w = c.window;
        let valid = c.witnessed && !c.conflict;
        c.apply(valid);
        save.execute(params![
            id, reset, w.end, w.cutoff, w.percent, w.legacy, valid
        ])?;
    }
    Ok(())
}
