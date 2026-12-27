use std::{borrow::Cow, collections::HashMap, sync::LazyLock};

use chrono::{DateTime, Duration, Local, NaiveDate, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::{
    models::{
        CycleModelUsage, ObservedResetWindows, QuotaWindow, ResetCycleUsage, UsageHistory,
        UsagePeriod, WeeklyQuotaCycle,
    },
    pricing::{ModelPricing, TokenBreakdown},
    providers::{daily_usage::DailyUsageAccumulator, log_usage, pi_usage},
    storage::{CycleRecovery, Storage, StoredResetCycle},
};

use super::{
    mapper::{
        observe_weekly_quotas, ArgonPools, WeekAnchor, GEMINI_WEEKLY as WEEKLY_STORAGE_KEY,
        RESET_JITTER,
    },
    native_usage,
};

pub(super) const SOURCE_NOTE: &str = "Observed Antigravity usage · API list price estimate";
const GEMINI_NOTE: &str = "Locally observed Gemini usage · not account or billing totals";
const LEGACY_WINDOW_LEDGER: &str = "antigravity-gemini-weekly-windows";
const WEEKLY_ARGON_LEDGER: &str = "antigravity-gemini-weekly-argon";
const ARGON_MODEL: &str = "gemini-4-argon";
// The paid-Pro migration was announced on Nov 23, 2026. Do not infer membership
// on the transition day or use this date as evidence of the current plan.
const ARGON_SHARED_FIRST_UTC_DAY: i64 = 1_795_478_400;

pub(in crate::providers) struct LocalEvent {
    pub timestamp: DateTime<Utc>,
    pub model: String,
    pub source: &'static str,
    pub tokens: TokenBreakdown,
    pub total: u64,
    pub cache_usage: Option<(u64, u64)>,
    pub pricing_complete: bool,
}

// Model names are displayed and persisted. Never treat free text in a transcript,
// generation file or pi model field as a model identifier.
pub(in crate::providers) fn safe_model_name(raw: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)^(?:",
            r"(?:models/)?gemini(?:[- ][2-9](?:\.[0-9])?[- ](?:carbon|neon|argon|hydrogen|helium|pro|flash|ultra)|[- ](?:carbon|neon|argon|hydrogen|helium))(?:[- ](?:lite|image|live|preview|tiered)){0,2}",
            r"|claude[- ](?:haiku|sonnet|opus|fable)[- ][3-9](?:[.-][0-9])?(?:-20[0-9]{6})?",
            r"|gpt[- ](?:oss[- ](?:20b|120b)|[4-9](?:\.[0-9]|o)?(?:[- ](?:astra|sol|luna|terra|mini|nano|codex|pro))?)",
            r")(?:-(?:thinking|minimal|low|medium|high|xhigh|extra|max)| \((?:thinking|minimal|low|medium|high|xhigh|extra|max)\))?$"
        )).expect("valid model identifier grammar")
    });
    raw.len() <= 96 && raw.is_ascii() && NAME.is_match(raw)
}

pub(in crate::providers) struct PiObservation {
    pub request: Option<String>,
    pub event: LocalEvent,
}

#[derive(Default)]
pub(super) struct Observations {
    pub(super) native: Vec<LocalEvent>,
    pub(super) pi: Vec<PiObservation>,
    pub(super) incomplete: bool,
    // No timestamp survives for the disputed step. This challenges an
    // unsupported archive, not independent observations in the same session.
    pub(super) unlocated_conflict: bool,
}

#[derive(Clone, Copy, Deserialize)]
struct Window {
    start: DateTime<Utc>,
    reset: DateTime<Utc>,
}

impl Window {
    fn observed(quotas: &[QuotaWindow], id: &str, now: DateTime<Utc>) -> Option<(Self, f64)> {
        let quota = quotas
            .iter()
            .find(|quota| quota.id == id && !quota.estimated)?;
        let reset = quota.resets_at.filter(|reset| *reset > now)?;
        let duration = Duration::try_seconds(i64::try_from(quota.period_seconds).ok()?)?;
        let start = reset.checked_sub_signed(duration)?;
        (start <= now).then_some((Self { start, reset }, quota.used_percent))
    }

    fn contains(self, timestamp: DateTime<Utc>) -> bool {
        self.start <= timestamp && timestamp < self.reset
    }
}

#[derive(Deserialize, Serialize)]
struct SharedArgonSpan {
    from: DateTime<Utc>,
    through: DateTime<Utc>,
}

#[derive(Deserialize, Serialize)]
struct WeeklyArgonEvidence {
    started_at: DateTime<Utc>,
    shared: Vec<SharedArgonSpan>,
    separate_at: Option<DateTime<Utc>>,
}

impl WeeklyArgonEvidence {
    fn observe(&mut self, through: DateTime<Utc>, shared: bool) -> bool {
        let separate_at = self.separate_at;
        if separate_at.is_some_and(|at| through <= at)
            || self
                .shared
                .last()
                .is_some_and(|span| through <= span.through)
        {
            return false;
        }
        if !shared {
            self.separate_at = Some(through);
        } else if let Some(span) = self
            .shared
            .last_mut()
            .filter(|span| separate_at.is_none_or(|at| at < span.through))
        {
            span.through = through;
        } else {
            self.shared.push(SharedArgonSpan {
                // A shared report applies to its own week. If Argon was separately
                // metered during that week, a later shared report cannot date the switch.
                from: separate_at.map_or(self.started_at, |_| through),
                through,
            });
        }
        true
    }

    fn includes(&self, timestamp: DateTime<Utc>) -> bool {
        let index = self.shared.partition_point(|span| span.through < timestamp);
        self.shared
            .get(index)
            .is_some_and(|span| span.from <= timestamp)
    }
}

struct Week {
    window: Window,
    ended_at: Option<DateTime<Utc>>,
    argon: Option<WeeklyArgonEvidence>,
    latest_usage_at: Option<DateTime<Utc>>,
    uncertain_until: Option<DateTime<Utc>>,
}

impl Week {
    fn new(window: Window) -> Self {
        Self {
            window,
            ended_at: None,
            argon: None,
            latest_usage_at: None,
            uncertain_until: None,
        }
    }

    fn observe_argon(&mut self, member: Option<bool>, through: DateTime<Utc>) -> bool {
        let Some(shared) = member else {
            return false;
        };
        self.argon
            .get_or_insert_with(|| WeeklyArgonEvidence {
                started_at: self.window.start,
                shared: Vec::new(),
                separate_at: None,
            })
            .observe(through, shared)
    }

    fn end(&self) -> DateTime<Utc> {
        self.ended_at.unwrap_or(self.window.reset)
    }

    fn contains(&self, timestamp: DateTime<Utc>) -> bool {
        self.window.start <= timestamp && timestamp < self.end()
    }
}

fn restore_weeks(
    storage: &Storage,
    stored: &[StoredResetCycle],
    history: &[WeeklyQuotaCycle],
) -> Result<Vec<Week>, log_usage::LogCacheError> {
    let mut weeks: Vec<_> = stored
        .iter()
        .rev()
        .map(|record| {
            let mut week = Week::new(Window {
                start: record.cycle.started_at,
                reset: record.cycle.scheduled_reset_at,
            });
            week.ended_at = record.cycle.ended_at;
            week.uncertain_until = record.recovery.uncertain_until;
            week
        })
        .collect();
    if weeks.is_empty() {
        // These pre-receipt windows contain no percentages. Collapse duplicate
        // timers only on import, never on the actual starts of stored segments.
        let mut legacy = storage.load_usage_events::<Window>(LEGACY_WINDOW_LEDGER, "", 1)?;
        legacy.sort_unstable_by_key(|window| window.start);
        for window in legacy {
            if let Some(prior) = weeks.last_mut() {
                if (window.reset - prior.window.reset).abs() <= RESET_JITTER {
                    prior.window.reset = window.reset;
                    continue;
                }
                prior.ended_at = Some(prior.window.reset.min(window.start));
            }
            weeks.push(Week::new(window));
        }
    }
    // The old provider could save a report without any local scan. Restore
    // that open anchor, not hypothetical quota readings for local-only rows.
    if let Some(row) = history
        .iter()
        .find(|row| row.quota_id == WEEKLY_STORAGE_KEY)
        .filter(|row| {
            row.ended_at.is_none()
                && row.started_at <= row.last_observed_at
                && row.last_observed_at < row.scheduled_reset_at
                && weeks
                    .last()
                    .is_none_or(|week| week.window.start < row.started_at)
        })
    {
        if let Some(prior) = weeks.last_mut().filter(|prior| prior.ended_at.is_none()) {
            prior.ended_at = Some(prior.window.reset.min(row.started_at));
        }
        weeks.push(Week::new(Window {
            start: row.started_at,
            reset: row.scheduled_reset_at,
        }));
    }
    Ok(weeks)
}

fn restore_weekly_argon(
    storage: &Storage,
    weeks: &mut [Week],
    stored: &[StoredResetCycle],
    current: Option<bool>,
    now: DateTime<Utc>,
) -> Result<(), log_usage::LogCacheError> {
    if weeks.is_empty() {
        return Ok(());
    }
    let mut evidence_by_start: HashMap<_, _> = storage
        .load_usage_events::<WeeklyArgonEvidence>(WEEKLY_ARGON_LEDGER, "", 1)?
        .into_iter()
        .map(|evidence| (evidence.started_at, evidence))
        .collect();
    let mut previous = stored.iter().rev().peekable();
    let count = weeks.len();
    let mut changed = Vec::new();
    for (index, week) in weeks.iter_mut().enumerate() {
        let saved = previous.next_if(|record| record.cycle.started_at == week.window.start);
        week.argon = evidence_by_start.remove(&week.window.start);
        // Before evidence was stored independently, only an open week could
        // have admitted Argon. Its saved model row proves that report was
        // positive through the last scan, not through the scheduled reset.
        let mut updated = false;
        if week.argon.is_none() {
            if let Some(saved) = saved.filter(|record| {
                record.cycle.ended_at.is_none()
                    && record.cycle.model_usage.as_ref().is_some_and(|models| {
                        models
                            .iter()
                            .any(|model| model.model == ARGON_MODEL && model.total_tokens > 0)
                    })
            }) {
                updated = week.observe_argon(Some(true), saved.recovery.covered_until);
            }
        }
        if index + 1 == count {
            updated |= week.observe_argon(current, now);
        }
        if updated {
            changed.extend(week.argon.as_ref());
        }
    }
    if !changed.is_empty() {
        storage.record_usage_events(WEEKLY_ARGON_LEDGER, "", 1, &changed, |evidence| {
            log_usage::usage_event_key(&evidence.started_at)
        })?;
    }
    Ok(())
}

struct PricedEvent<'a> {
    usage: &'a LocalEvent,
    model: &'a str,
    cost: Option<f64>,
    unknown_model: bool,
}

impl PricedEvent<'_> {
    fn add_to(&self, accumulator: &mut DailyUsageAccumulator, date: NaiveDate) {
        let usage = self.usage;
        match self.cost {
            Some(cost) => accumulator.add_variant(
                date,
                usage.total,
                cost,
                self.model,
                usage.source,
                usage.cache_usage,
            ),
            None => {
                accumulator.add_unpriced_variant(
                    date,
                    usage.total,
                    self.model,
                    usage.source,
                    usage.cache_usage,
                );
                if self.unknown_model {
                    accumulator.add_unknown_model(date, self.model);
                }
            }
        }
    }
}

#[derive(Default)]
struct WeekUsage {
    totals: DailyUsageAccumulator,
    models: HashMap<String, CycleModelUsage>,
}

impl WeekUsage {
    fn add(&mut self, event: &PricedEvent<'_>, date: NaiveDate, partial: bool) {
        event.add_to(&mut self.totals, date);
        let model = self
            .models
            .entry(event.model.to_lowercase())
            .or_insert_with(|| CycleModelUsage {
                model: event.model.to_owned(),
                total_tokens: 0,
                request_count: Some(0),
                cost_usd: None,
                cost_complete: true,
            });
        model.total_tokens = model.total_tokens.saturating_add(event.usage.total);
        model.request_count = model.request_count.map(|count| count.saturating_add(1));
        model.cost_complete &= !partial && event.cost.is_some();
        if let Some(cost) = event.cost {
            model.cost_usd = Some(model.cost_usd.unwrap_or(0.0) + cost);
        }
    }

    fn build(self, week: &Week) -> ResetCycleUsage {
        let usage = self.totals.period(GEMINI_NOTE).unwrap_or(UsagePeriod {
            tokens: 0,
            estimated_cost_usd: None,
            estimated_limit_usd: None,
            reference_limit_usd: None,
            quota_used_percent: None,
            subscription_estimate: None,
            cost_estimated: true,
            estimate_complete: true,
            model_breakdown: None,
            unknown_models: Vec::new(),
        });
        let mut models: Vec<_> = self.models.into_values().collect();
        models.sort_by(|a, b| {
            b.total_tokens
                .cmp(&a.total_tokens)
                .then_with(|| a.model.cmp(&b.model))
        });
        ResetCycleUsage {
            started_at: week.window.start,
            ended_at: week.ended_at,
            scheduled_reset_at: week.window.reset,
            usage,
            model_usage: (!models.is_empty()).then_some(models),
        }
    }
}

pub(super) fn apply_quota(period: &mut UsagePeriod, percent: Option<f64>) {
    // Preserve complete estimates' normalization, but never turn an invalid
    // observation into 100% evidence for a partial subtotal.
    period.quota_used_percent = percent
        .filter(|value| {
            value.is_finite() && (period.estimate_complete || (0.0..=100.0).contains(value))
        })
        .map(|value| value.clamp(0.0, 100.0));
    let limit = period
        .estimated_cost_usd
        .filter(|cost| cost.is_finite() && *cost > 0.0)
        .zip(period.quota_used_percent.filter(|value| *value > 0.0))
        .map(|(cost, value)| cost / (value / 100.0))
        .filter(|estimate| estimate.is_finite() && *estimate > 0.0);
    // The priced subtotal is still useful when some observations are missing.
    // Never promote it into the complete API-price estimate.
    (period.estimated_limit_usd, period.reference_limit_usd) = if period.estimate_complete {
        (limit, None)
    } else {
        (None, limit)
    };
}

pub(super) fn collect(storage: &Storage) -> Result<Observations, log_usage::LogCacheError> {
    let mut events = native_usage::scan_with_status(storage)?;
    let (pi, incomplete) = pi_usage::antigravity_events(storage)?;
    events.pi = pi;
    events.incomplete |= incomplete;
    Ok(events)
}

fn same_subtotal(saved: Option<f64>, current: Option<f64>) -> bool {
    // The JSON round trip may differ by one floating-point unit.
    saved == current
        || saved.zip(current).is_some_and(|(a, b)| {
            a.is_finite() && b.is_finite() && (a - b).abs() <= f64::EPSILON * a.abs().max(b.abs())
        })
}

fn saved_quota_percent(
    record: &StoredResetCycle,
    cycle: &ResetCycleUsage,
    week: &Week,
) -> Option<f64> {
    let saved = &record.cycle;
    let percent = saved.usage.quota_used_percent?;
    let through = record.recovery.covered_until;
    if record.recovery.boundary_conflict
        || saved.scheduled_reset_at != cycle.scheduled_reset_at
        || through < cycle.started_at
        || through > week.end()
        || week.latest_usage_at.is_some_and(|latest| latest > through)
    {
        return None;
    }
    // A pre-upgrade scan time is not a receipt, even if the original cost
    // was complete. Only the original window and subtotal may reuse it.
    if !record.recovery.cutoff_is_quota_observation
        && (saved
            .ended_at
            .is_some_and(|end| Some(end) != cycle.ended_at)
            || saved.usage.tokens != cycle.usage.tokens
            || !same_subtotal(
                saved.usage.estimated_cost_usd,
                cycle.usage.estimated_cost_usd,
            ))
    {
        return None;
    }
    Some(percent)
}

pub(super) fn update_usage(
    storage: &Storage,
    events: Observations,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    quotas: &[QuotaWindow],
    shared_argon: ArgonPools,
) -> Result<UsageHistory, log_usage::LogCacheError> {
    let stored = storage.load_reset_cycles("antigravity", "", WEEKLY_STORAGE_KEY)?;
    let mut history = storage.load_antigravity_quota_history()?;
    let stale = history
        .iter()
        .find(|row| row.quota_id == WEEKLY_STORAGE_KEY)
        .is_some_and(|row| now < row.last_observed_at || row.ended_at.is_some_and(|end| now < end));
    let mut weeks = restore_weeks(storage, &stored, &history)?;
    let anchor = weeks.last().map(|week| WeekAnchor {
        start: week.window.start,
        reset: week.window.reset,
        end: week.ended_at,
    });
    let update = observe_weekly_quotas(&mut history, quotas, now, anchor);
    if let Some(last) = weeks.last_mut() {
        if let Some(end) = update.gemini_end {
            last.ended_at = Some(end);
        } else if last.window.reset <= now && last.ended_at.is_none() {
            last.ended_at = Some(last.window.reset);
        }
    }
    let current_percent = update.gemini_percent;
    if current_percent.is_some() {
        let row = history
            .iter()
            .find(|row| row.quota_id == WEEKLY_STORAGE_KEY)
            .unwrap();
        if let Some(last) = weeks
            .last_mut()
            .filter(|week| week.window.start == row.started_at)
        {
            last.window.reset = row.scheduled_reset_at;
            last.ended_at = None;
        } else {
            let mut week = Week::new(Window {
                start: row.started_at,
                reset: row.scheduled_reset_at,
            });
            week.uncertain_until = update.uncertain_until;
            weeks.push(week);
        }
    }
    let current_argon = if current_percent.is_some() {
        shared_argon.weekly
    } else {
        None
    };
    restore_weekly_argon(storage, &mut weeks, &stored, current_argon, now)?;
    let incomplete = events.incomplete;
    let unlocated_conflict = events.unlocated_conflict;
    let mut usage = aggregate(
        events,
        now,
        pricing,
        Window::observed(quotas, "geminiPro", now),
        current_percent.is_some(),
        &mut weeks,
        shared_argon.session,
    );
    let mut previous = stored.iter().rev().peekable();
    let changed: Vec<_> = usage
        .weekly_cycles
        .iter_mut()
        .rev()
        .zip(&weeks)
        .filter_map(|(cycle, week)| {
            let saved = previous.next_if(|record| record.cycle.started_at == cycle.started_at);
            // Earlier scans do not include later dated requests. They cannot
            // replace the archived subtotal or its receipt, even on disconnect.
            if stale {
                return None;
            }
            let live = current_percent.filter(|_| cycle.ended_at.is_none());
            // A legacy tombstone without a surviving copy cannot be dated.
            // Only a shortfall against the same archived window is evidence of
            // missing usage. Keep that baseline across replays, not its charges.
            let prior_tokens = saved
                .filter(|record| {
                    unlocated_conflict
                        && week.end()
                            == record
                                .cycle
                                .ended_at
                                .unwrap_or(record.cycle.scheduled_reset_at)
                })
                .map_or(0, |record| {
                    record
                        .recovery
                        .baseline_tokens
                        .max(record.cycle.usage.tokens)
                });
            if cycle.usage.tokens < prior_tokens {
                cycle.usage.estimate_complete = false;
                // The entire observed span is inside this calendar range.
                // Do not invent a specific affected day or five-hour window.
                if cycle.started_at.with_timezone(&Local).date_naive() >= first_usage_date(now) {
                    if let Some(month) = &mut usage.last_30_days {
                        month.estimate_complete = false;
                    }
                }
            }
            if let Some(record) = saved.filter(|record| {
                cycle.usage.tokens == 0
                    && (incomplete || !cycle.usage.estimate_complete)
                    && (week.end()
                        == record
                            .cycle
                            .ended_at
                            .unwrap_or(record.cycle.scheduled_reset_at)
                        || (record.recovery.cutoff_is_quota_observation
                            && record.recovery.covered_until < week.end()))
            }) {
                // A failed/revoked scan cannot disprove the archived subtotal.
                // Advance the timer, but do not publish stale costs as a live reading.
                return (live.is_some()
                    || cycle.ended_at != record.cycle.ended_at
                    || cycle.scheduled_reset_at != record.cycle.scheduled_reset_at)
                    .then(|| {
                        let mut archived = record.clone();
                        archived.cycle.ended_at = cycle.ended_at;
                        archived.cycle.scheduled_reset_at = cycle.scheduled_reset_at;
                        if live.is_some() {
                            archived.cycle.usage.estimate_complete = false;
                            apply_quota(&mut archived.cycle.usage, live);
                            archived.recovery.covered_until = now;
                            archived.recovery.cutoff_is_quota_observation = true;
                        }
                        archived
                    });
            }
            if let Some(record) = saved.filter(|_| cycle.usage.tokens == 0 && live.is_none()) {
                // With neither a report nor local usage, leave the hidden open week intact.
                let end = cycle.ended_at?;
                let previous_end = record
                    .cycle
                    .ended_at
                    .unwrap_or(record.cycle.scheduled_reset_at);
                // Never reuse a subtotal after an early split.
                if end == previous_end {
                    // A revoked native step can leave no dated events at all.
                    // Keep the archive, but never publish its old subtotal from
                    // an incomplete scan or use it to recover a quota estimate.
                    if !cycle.usage.estimate_complete {
                        return None;
                    }
                    cycle.usage.clone_from(&record.cycle.usage);
                    cycle.model_usage.clone_from(&record.cycle.model_usage);
                }
            }
            let baseline_tokens = cycle.usage.tokens.max(prior_tokens);
            let percent = live.or_else(|| saved_quota_percent(saved?, cycle, week));
            apply_quota(&mut cycle.usage, percent);
            // Only a fresh quota report moves this cutoff, even if the rounded
            // percentage is unchanged. A disconnected replay is not a reading.
            let covered_until = if live.is_some() {
                now
            } else {
                saved.map_or(cycle.started_at, |record| record.recovery.covered_until)
            };
            let cutoff_is_quota_observation = live.is_some()
                || (percent.is_some()
                    && saved.is_some_and(|record| record.recovery.cutoff_is_quota_observation));
            saved
                .is_none_or(|record| {
                    record.cycle != *cycle
                        || record.recovery.baseline_tokens != baseline_tokens
                        || record.recovery.covered_until != covered_until
                        || record.recovery.cutoff_is_quota_observation
                            != cutoff_is_quota_observation
                        || record.recovery.uncertain_until != week.uncertain_until
                })
                .then(|| StoredResetCycle {
                    cycle: cycle.clone(),
                    recovery: CycleRecovery {
                        baseline_tokens,
                        merged_balances: Vec::new(),
                        covered_until,
                        cutoff_is_quota_observation,
                        boundary_conflict: false,
                        uncertain_until: week.uncertain_until,
                        baseline_excludes_omp_image_usage: false,
                    },
                    exhausted_at: None,
                })
        })
        .collect();
    if update.changed || !changed.is_empty() {
        storage.save_antigravity_weeks(&history, &changed)?;
    }
    supplement_closed_quotas(&history, &mut usage.weekly_cycles, &weeks, now);
    publish_weeks(&mut usage, current_percent);
    Ok(usage)
}

// Supplement only at projection time so a later import past the observation
// cannot inherit a stale percent.
fn supplement_closed_quotas(
    history: &[WeeklyQuotaCycle],
    cycles: &mut [ResetCycleUsage],
    weeks: &[Week],
    now: DateTime<Utc>,
) {
    for (cycle, week) in cycles.iter_mut().zip(weeks.iter().rev()) {
        let Some(end) = cycle.ended_at.filter(|end| *end <= now) else {
            continue;
        };
        let Some(latest) = week.latest_usage_at else {
            continue;
        };
        if cycle.usage.tokens == 0 || cycle.usage.quota_used_percent.is_some() {
            continue;
        }
        if let Some(observation) = history.iter().find(|row| {
            row.quota_id == WEEKLY_STORAGE_KEY
                && row.started_at == cycle.started_at
                && row.scheduled_reset_at == cycle.scheduled_reset_at
                && row.ended_at.unwrap_or(row.scheduled_reset_at) == end
                && row.last_observed_at >= latest
                // A nonzero drop cuts at the previous receipt. Requests at
                // this instant belong to the next segment, the receipt does not.
                && row.started_at <= row.last_observed_at
                && row.last_observed_at <= end
                && row.last_observed_at < row.scheduled_reset_at
                && (0.0..=100.0).contains(&row.last_observed_used_percent)
        }) {
            apply_quota(
                &mut cycle.usage,
                Some(observation.last_observed_used_percent),
            );
        }
    }
}

fn publish_weeks(usage: &mut UsageHistory, current_percent: Option<f64>) {
    usage.weekly_cycles.retain(|cycle| {
        cycle.usage.tokens > 0 && (cycle.ended_at.is_some() || current_percent.is_some())
    });
    usage.weekly_cycle = usage
        .weekly_cycles
        .first()
        .filter(|cycle| cycle.ended_at.is_none())
        .map(|current| current.usage.clone());
}

pub(super) fn current_windows(quotas: &[QuotaWindow], now: DateTime<Utc>) -> ObservedResetWindows {
    ObservedResetWindows {
        session: Window::observed(quotas, "geminiPro", now).is_some(),
        weekly: Window::observed(quotas, "geminiWeekly", now).is_some(),
    }
}

// Native steps and pi messages have independent request identifiers. An exact split
// can rule out overlap; it cannot prove identity. Compare absolute instants (not local
// dates) and keep only the native observation of a potential copy. Neither ledger is
// modified. A later scan can separate them when better counter/model evidence arrives.
const CROSS_SOURCE_SKEW: Duration = Duration::minutes(5);

fn comparable_model<'a>(raw: &'a str, pricing: &'a ModelPricing) -> Cow<'a, str> {
    if !safe_model_name(raw) {
        return Cow::Borrowed("Unattributed");
    }
    // Some aliases (notably Hydrogen) require the full effort suffix. Also
    // resolve the normalized slug when only a display name or variant was logged.
    if let Some(canonical) = pricing.supplement.canonical_name(raw) {
        return Cow::Borrowed(canonical);
    }
    let slug = model_slug(raw.strip_prefix("models/").unwrap_or(raw));
    if slug != raw {
        if let Some(canonical) = pricing.supplement.canonical_name(&slug) {
            return Cow::Borrowed(canonical);
        }
    }
    slug
}

fn compatible_requests(native: &LocalEvent, pi: &LocalEvent, pricing: &ModelPricing) -> bool {
    if native.pricing_complete && pi.pricing_complete {
        if native.total != pi.total || native.tokens != pi.tokens {
            return false;
        }
    } else {
        let a = native.tokens;
        let b = pi.tokens;
        if (native.pricing_complete && native.total < pi.total)
            || (pi.pricing_complete && pi.total < native.total)
            || native
                .cache_usage
                .zip(pi.cache_usage)
                .is_some_and(|(a, b)| a != b)
            || [
                (a.input, b.input),
                (a.cache_read, b.cache_read),
                (a.output, b.output),
            ]
            .into_iter()
            .any(|(a, b)| a != 0 && b != 0 && a != b)
        {
            return false;
        }
    }
    let a = comparable_model(&native.model, pricing);
    let b = comparable_model(&pi.model, pricing);
    a == "Unattributed" || b == "Unattributed" || a == b
}

#[derive(Clone, Copy, Default)]
struct PiOverlap {
    partial: bool,
    skip: bool,
}

// v5 ledger keys include the raw model, so two copies of one pi request can have
// different keys. Preserve both rows and reconcile only the projected observations.
fn reconcile_pi(pi: &mut Vec<PiObservation>, pricing: &ModelPricing) -> Vec<PiOverlap> {
    pi.sort_unstable_by(|a, b| {
        a.event
            .timestamp
            .cmp(&b.event.timestamp)
            .then_with(|| b.request.cmp(&a.request))
    });
    pi.dedup_by(|next, retained| {
        if next.request.is_none()
            || next.request != retained.request
            || next.event.timestamp != retained.event.timestamp
        {
            return false;
        }
        let a = &mut retained.event;
        let b = &next.event;
        if comparable_model(&a.model, pricing) != comparable_model(&b.model, pricing) {
            // The request is known but its pool and price are not.
            a.model.clear();
            a.pricing_complete = false;
        }
        if a.total != b.total || a.tokens != b.tokens || a.cache_usage != b.cache_usage {
            a.total = a.total.max(b.total);
            a.cache_usage = None;
            a.pricing_complete = false;
            if a.total > 0 {
                a.tokens = TokenBreakdown::default();
            } else if a.tokens.total_tokens() == 0 {
                a.tokens = b.tokens;
            }
        }
        a.pricing_complete &= b.pricing_complete;
        true
    });

    let mut hits = vec![PiOverlap::default(); pi.len()];
    // Earlier redacted ledgers cannot prove independence. Do not merge distinct
    // known IDs. With no ID, an identical observation can only be a partial subtotal.
    let mut offset = 0;
    for group in pi.chunk_by(|a, b| a.event.timestamp == b.event.timestamp) {
        if group.len() == 1 {
            hits[offset].partial = group[0].request.is_none();
        } else if group.last().is_some_and(|row| row.request.is_none()) {
            let mut seen = HashMap::new();
            for (index, row) in group.iter().enumerate() {
                let index = offset + index;
                let event = &row.event;
                let t = event.tokens;
                let signature = (
                    comparable_model(&event.model, pricing),
                    event.total,
                    t.input,
                    t.cache_read,
                    t.cache_write_5m,
                    t.cache_write_1h,
                    t.cache_write_12h,
                    t.output,
                );
                let first = *seen.entry(signature).or_insert(index);
                if row.request.is_none() {
                    hits[first].partial = true;
                    hits[index].partial = true;
                    hits[index].skip = first != index;
                }
            }
        }
        offset += group.len();
    }
    hits
}

impl Observations {
    fn overlaps(
        &mut self,
        now: DateTime<Utc>,
        pricing: &ModelPricing,
    ) -> (Vec<bool>, Vec<PiOverlap>) {
        if self.pi.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut pi_hits = reconcile_pi(&mut self.pi, pricing);
        let mut native_hits = vec![false; self.native.len()];
        for (index, native) in self.native.iter().enumerate() {
            if native.timestamp > now || native.total == 0 {
                continue;
            }
            let start = self
                .pi
                .partition_point(|row| native.timestamp - row.event.timestamp > CROSS_SOURCE_SKEW);
            for (offset, row) in self.pi[start..].iter().enumerate() {
                let pi = &row.event;
                if pi.timestamp > now || pi.timestamp - native.timestamp > CROSS_SOURCE_SKEW {
                    break;
                }
                if pi.total > 0 && compatible_requests(native, pi, pricing) {
                    native_hits[index] = true;
                    pi_hits[start + offset] = PiOverlap {
                        partial: true,
                        skip: true,
                    };
                }
            }
        }
        (native_hits, pi_hits)
    }
}

fn first_usage_date(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&Local)
        .date_naive()
        .checked_sub_days(chrono::Days::new(29))
        .unwrap_or(NaiveDate::MIN)
}

fn aggregate(
    mut events: Observations,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    session: Option<(Window, f64)>,
    current_week: bool,
    weeks: &mut [Week],
    session_argon: bool,
) -> UsageHistory {
    let mut week_usage: Vec<_> = (0..weeks.len()).map(|_| WeekUsage::default()).collect();
    let mut daily = DailyUsageAccumulator::default();
    let mut session_usage = DailyUsageAccumulator::default();
    let oldest_date = first_usage_date(now);
    let (native_hits, pi_hits) = events.overlaps(now, pricing);
    let native = events
        .native
        .iter()
        .enumerate()
        .map(|(i, event)| (event, native_hits.get(i).copied().unwrap_or(false), false));
    let pi = events
        .pi
        .iter()
        .zip(pi_hits)
        .map(|(row, overlap)| (&row.event, overlap.partial, overlap.skip));
    for (usage, uncertain, skip) in native.chain(pi) {
        // Only a verified zero is idle. A retained conflict can have lost
        // every counter, but still identifies the day and windows it affects.
        if usage.timestamp > now
            || (usage.pricing_complete && usage.total == 0 && usage.tokens.total_tokens() == 0)
        {
            continue;
        }
        let date = usage.timestamp.with_timezone(&Local).date_naive();
        let model = comparable_model(&usage.model, pricing);
        let gemini = gemini_model(&model);
        // A missing or revoked model may belong to either pool. Do not
        // allocate its tokens to Gemini, or extrapolate across its timestamp.
        let unattributed = model == "Unattributed";
        let argon =
            model == ARGON_MODEL && usage.timestamp.timestamp() >= ARGON_SHARED_FIRST_UTC_DAY;
        let session_hit = (unattributed || gemini || (argon && session_argon))
            && session.is_some_and(|(window, _)| window.contains(usage.timestamp));
        let week = (unattributed || gemini || argon)
            .then(|| {
                // Canonical windows are ascending and never overlap.
                let after = weeks.partition_point(|week| week.window.start <= usage.timestamp);
                after.checked_sub(1).filter(|&index| {
                    let week = &weeks[index];
                    week.contains(usage.timestamp)
                        && (unattributed
                            || gemini
                            || week
                                .argon
                                .as_ref()
                                .is_some_and(|evidence| evidence.includes(usage.timestamp)))
                })
            })
            .flatten();
        if date < oldest_date && !session_hit && week.is_none() {
            continue;
        }
        // A gap or a possible copy past the last receipt also prevents
        // extrapolating a closed week's subtotal from that stale percentage.
        if let Some(index) = week {
            let latest = &mut weeks[index].latest_usage_at;
            *latest = (*latest).max(Some(usage.timestamp));
        }
        // Record both sides of unresolved overlaps, including a copy on the other
        // side of midnight or a reset, and zero totals with conflicting evidence.
        if uncertain || events.incomplete || usage.total == 0 || unattributed {
            if date >= oldest_date {
                daily.mark_incomplete(date);
            }
            if session_hit {
                session_usage.mark_incomplete(date);
            }
            if let Some(index) = week {
                week_usage[index].totals.mark_incomplete(date);
            }
        }
        if skip || usage.total == 0 {
            continue;
        }
        let cost = (!unattributed && usage.pricing_complete)
            .then(|| pricing.estimated_cost_at(&model, usage.tokens, true, usage.timestamp))
            .flatten();
        let unknown_model = cost.is_none() && (unattributed || pricing.resolve(&model).is_none());
        let event = PricedEvent {
            usage,
            model: &model,
            cost,
            unknown_model,
        };
        if date >= oldest_date {
            event.add_to(&mut daily, date);
        }
        if unattributed {
            continue;
        }
        if session_hit {
            event.add_to(&mut session_usage, date);
        }
        if let Some(index) = week {
            // A second reset can put the previous gap's inclusive endpoint
            // exactly at this segment's start. Keep that one request partial.
            if weeks[index].uncertain_until.is_some_and(|until| {
                usage.timestamp > weeks[index].window.start && usage.timestamp <= until
            }) || (index > 0
                && weeks[index - 1]
                    .uncertain_until
                    .is_some_and(|until| usage.timestamp <= until))
            {
                week_usage[index].totals.mark_incomplete(date);
            }
            week_usage[index].add(&event, date, uncertain || events.incomplete);
        }
    }
    let mut usage = daily.build(now, SOURCE_NOTE);
    usage.observed_reset_windows = Some(ObservedResetWindows {
        session: session.is_some(),
        weekly: current_week,
    });
    usage.session_cycle = session_usage
        .period(GEMINI_NOTE)
        .filter(|period| period.tokens > 0);
    if let (Some(period), Some((_, percent))) = (&mut usage.session_cycle, session) {
        apply_quota(period, Some(percent));
    }
    usage.weekly_cycles = weeks
        .iter()
        .zip(week_usage)
        .rev()
        .map(|(week, usage)| usage.build(week))
        .collect();
    usage
}

fn model_slug(raw: &str) -> Cow<'_, str> {
    let value = raw.trim();
    if value.is_empty() {
        return "Unattributed".into();
    }
    let lower = if value.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(value.to_ascii_lowercase())
    } else {
        Cow::Borrowed(value)
    };
    let base = [
        "minimal", "low", "medium", "high", "extra", "xhigh", "thinking",
    ]
    .into_iter()
    .find_map(|effort| {
        lower
            .strip_suffix(effort)
            .and_then(|prefix| prefix.strip_suffix('-'))
            .or_else(|| {
                lower
                    .strip_suffix(')')
                    .and_then(|prefix| prefix.strip_suffix(effort))
                    .and_then(|prefix| prefix.strip_suffix(" ("))
            })
    })
    .unwrap_or(&lower);
    match base {
        "gemini-3.1-pro" | "gemini 3.1 pro" => "gemini-3.1-pro-preview".into(),
        "gemini-helium" | "gemini helium" | "gemini-4-helium" | "gemini 4 helium" => {
            "gemini-helium".into()
        }
        "gemini-carbon" | "gemini carbon" => "gemini-4-carbon".into(),
        "gemini-neon" | "gemini neon" => "gemini-4-neon".into(),
        "gemini-hydrogen" | "gemini hydrogen" => "gemini-4-hydrogen".into(),
        "claude-sonnet-5.5" | "claude sonnet 5.5" => "claude-sonnet-5-5".into(),
        "claude-opus-5.5" | "claude opus 5.5" => "claude-opus-5-5".into(),
        "claude-haiku-5.5" | "claude haiku 5.5" => "claude-haiku-5-5".into(),
        "claude-fable-5.2" | "claude fable 5.2" => "claude-fable-5-2".into(),
        "claude-fable-5.1" | "claude fable 5.1" => "claude-fable-5-1".into(),
        _ if base.contains(' ') => Cow::Owned(base.replace(' ', "-")),
        _ => {
            let length = base.len();
            match lower {
                Cow::Borrowed(value) => Cow::Borrowed(&value[..length]),
                Cow::Owned(mut value) => {
                    value.truncate(length);
                    Cow::Owned(value)
                }
            }
        }
    }
}

fn gemini_model(model: &str) -> bool {
    // Known text models only: implicit routing labels, media and unknown models cannot establish a pool.
    matches!(
        model,
        "gemini-4-carbon"
            | "gemini-4-neon"
            | "gemini-4-hydrogen"
            | "gemini-helium"
            | "gemini-3.8-flash"
            | "gemini-3.7-flash"
            | "gemini-3.6-flash"
            | "gemini-3.5-flash"
            | "gemini-3.1-pro"
            | "gemini-3.1-pro-preview"
            | "gemini-3-pro-preview"
            | "gemini-3-flash"
            | "gemini-3-flash-preview"
            | "gemini-2.5-pro"
            | "gemini-2.5-flash"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{models::QuotaFormat, pricing::RequestSpeed};
    use serde_json::json;

    use crate::providers::antigravity::mapper::{parse_cli_quota_summary, QuotaReport};

    fn time(value: &str) -> DateTime<Utc> {
        value.parse().unwrap()
    }

    static PRICING: LazyLock<ModelPricing> = LazyLock::new(crate::pricing::test_bundled_pricing);

    fn native(events: Vec<LocalEvent>) -> Observations {
        Observations {
            native: events,
            ..Default::default()
        }
    }

    fn pi_rows(events: Vec<LocalEvent>) -> Vec<PiObservation> {
        events
            .into_iter()
            .enumerate()
            .map(|(i, event)| PiObservation {
                request: Some(i.to_string()),
                event,
            })
            .collect()
    }

    #[test]
    fn pi_alias_copies_count_once_before_and_after_deletion_while_distinct_ids_survive() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let db = root.join("usage.db");
        let now = time("2026-12-03T12:15:30Z");
        let quota = statusline_quota("2026-12-03T13:00:00Z", "2026-12-08T06:00:00Z");
        let write = |file: &str, id: &str, model: &str, timestamp| {
            std::fs::write(
                root.join(file),
                json!({
                    "type":"message","id":id,"timestamp":timestamp,
                    "message":{"role":"assistant","provider":"google-antigravity","model":model,
                        "usage":{"input":100,"output":0,"cacheRead":0,"cacheWrite":0,
                                 "totalTokens":100,"cost":{"total":900}}}
                })
                .to_string(),
            )
            .unwrap();
        };
        let observe = |expected: u64| {
            let storage = Storage::open(&db).unwrap();
            let (pi, incomplete) = pi_usage::antigravity_events_in(&storage, &root).unwrap();
            let history = update_usage(
                &storage,
                Observations {
                    pi,
                    incomplete,
                    ..Default::default()
                },
                now,
                &PRICING,
                &quota,
                ArgonPools::default(),
            )
            .unwrap();
            for period in [
                history.today,
                history.last_30_days,
                history.session_cycle,
                history.weekly_cycle,
            ] {
                let period = period.unwrap();
                assert_eq!(period.tokens, 100 * expected);
                assert!(period.estimate_complete);
                assert!(
                    (period.estimated_cost_usd.unwrap() - 0.0003 * expected as f64).abs() < 1e-12
                );
            }
            let week = &history.weekly_cycles[0];
            assert_limit(&week.usage, 41.0);
            let models = week.model_usage.as_ref().unwrap();
            assert_eq!(models.len(), 1);
            assert_eq!(models[0].model, "gemini-4-neon");
            assert_eq!(models[0].request_count, Some(expected));
            let rows = storage
                .load_usage_events::<serde_json::Value>("pi", "", 1)
                .unwrap();
            assert!(!serde_json::to_string(&rows).unwrap().contains("private-"));
            rows
        };
        write("first.jsonl", "private-request", "gemini-4-neon", now);
        write("copy.jsonl", "private-request", "Gemini 4 Neon (High)", now);
        let rows = observe(1);
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0]["antigravity_key"], rows[1]["antigravity_key"]);
        assert_eq!(
            rows[0]["antigravity_request"],
            rows[1]["antigravity_request"]
        );
        std::fs::remove_file(root.join("first.jsonl")).unwrap();
        std::fs::remove_file(root.join("copy.jsonl")).unwrap();
        observe(1);
        write("other.jsonl", "private-other", "gemini-4-neon", now);
        observe(2);
        write(
            "earlier.jsonl",
            "private-request",
            "gemini-4-neon",
            now - Duration::seconds(1),
        );
        observe(3);
        std::fs::remove_file(root.join("other.jsonl")).unwrap();
        std::fs::remove_file(root.join("earlier.jsonl")).unwrap();
        observe(3);
    }

    #[test]
    fn same_key_zero_copies_preserve_partial_windows_in_both_orders_after_reopen() {
        let now = time("2026-12-03T12:15:30Z");
        let quota = statusline_quota("2026-12-03T13:00:00Z", "2026-12-08T06:00:00Z");
        let message = |id: &str, input: Option<u64>| {
            json!({
                "type":"message", "id":id, "timestamp":now,
                "message":{"role":"assistant", "provider":"google-antigravity",
                    "model":"gemini-4-neon",
                    "usage":{"input":input,"output":0,"cacheRead":0,"cacheWrite":0,
                             "totalTokens":input.unwrap_or_default()}}
            })
            .to_string()
        };
        for (first, second, tokens, complete) in [
            (Some(100), Some(0), 200, false),
            (Some(0), Some(100), 200, false),
            // A conflict whose retained buckets are all zero still taints B's window.
            (None, Some(0), 100, false),
            (Some(0), Some(0), 100, true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let file = root.join("session.jsonl");
            std::fs::write(
                &file,
                [
                    message("a", first),
                    message("a", second),
                    message("b", Some(100)),
                ]
                .join("\n"),
            )
            .unwrap();
            for deleted in [false, true] {
                if deleted {
                    std::fs::remove_file(&file).unwrap();
                }
                let storage = Storage::open(&root.join("usage.db")).unwrap();
                let (pi, incomplete) = pi_usage::antigravity_events_in(&storage, &root).unwrap();
                assert!(!incomplete);
                let usage = update_usage(
                    &storage,
                    Observations {
                        pi,
                        ..Default::default()
                    },
                    now,
                    &PRICING,
                    &quota,
                    ArgonPools::default(),
                )
                .unwrap();
                for period in [
                    usage.today,
                    usage.last_30_days,
                    usage.session_cycle,
                    usage.weekly_cycle,
                ] {
                    let period = period.unwrap();
                    assert_eq!(period.tokens, tokens);
                    assert_eq!(period.estimate_complete, complete);
                    assert!((period.estimated_cost_usd.unwrap() - 0.0003).abs() < 1e-12);
                    assert_eq!(
                        period.estimated_limit_usd.is_some(),
                        complete && period.quota_used_percent.is_some()
                    );
                }
            }
        }
    }

    #[test]
    fn legacy_pi_copies_and_conflicting_splits_never_extrapolate_a_complete_window() {
        let now = time("2026-12-03T12:00:00Z");
        let quota = statusline_quota("2026-12-03T13:00:00Z", "2026-12-08T06:00:00Z");
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::open(&temp.path().join("usage.db")).unwrap();
        for (first_known, second_known) in [(false, false), (true, false), (true, true)] {
            let mut copy = event(now, "Gemini 4 Neon (High)", 80);
            if second_known {
                copy.tokens.input = 60;
                copy.tokens.output = 20;
                copy.cache_usage = Some((0, 60));
            }
            let rows = vec![
                PiObservation {
                    request: first_known.then(|| "same".into()),
                    event: event(now, "gemini-4-neon", 80),
                },
                PiObservation {
                    request: second_known.then(|| "same".into()),
                    event: copy,
                },
            ];
            let usage = update_usage(
                &storage,
                Observations {
                    pi: rows,
                    ..Default::default()
                },
                now,
                &PRICING,
                &quota,
                ArgonPools::default(),
            )
            .unwrap();
            for period in [usage.today, usage.session_cycle, usage.weekly_cycle] {
                let period = period.unwrap();
                assert_eq!(period.tokens, 80);
                assert!(!period.estimate_complete);
                assert_eq!(period.estimated_limit_usd, None);
                assert_eq!(period.estimated_cost_usd.is_some(), !second_known);
            }
            let model = &usage.weekly_cycles[0].model_usage.as_ref().unwrap()[0];
            assert_eq!(model.request_count, Some(1));
            assert!(!model.cost_complete);
        }
    }

    #[test]
    fn deleted_pre_digest_pi_ledger_stays_partial_without_raw_identifier_recovery() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let db = home.join("usage.db");
        let now = time("2026-12-03T12:15:30Z");
        let quota = statusline_quota("2026-12-03T13:00:00Z", "2026-12-08T06:00:00Z");
        let legacy = |model: &str| {
            json!({
                "card_id":"antigravity", "timestamp":now, "model":model,
                "antigravity_key":log_usage::usage_event_key(&(model, now)).unwrap(),
                "tokens":{"input":90,"cache_write_5m":0,"cache_write_1h":0,"cache_read":0,"output":0},
                "reported_total_tokens":90, "cache_usage":[0,90], "pricing_complete":true
            })
        };
        let rows = [legacy("gemini-4-neon"), legacy("Gemini 4 Neon (High)")];
        Storage::open(&db)
            .unwrap()
            .record_usage_events("pi", "", 1, &rows, |row| {
                Ok(row["antigravity_key"].as_str().unwrap().to_owned())
            })
            .unwrap();
        let storage = Storage::open(&db).unwrap();
        let (pi, incomplete) = pi_usage::antigravity_events_in(&storage, &home).unwrap();
        let usage = update_usage(
            &storage,
            Observations {
                pi,
                incomplete,
                ..Default::default()
            },
            now,
            &PRICING,
            &quota,
            ArgonPools::default(),
        )
        .unwrap();
        let period = usage.weekly_cycle.unwrap();
        assert_eq!(period.tokens, 90);
        assert!(!period.estimate_complete);
        assert!(period.estimated_limit_usd.is_none());
        assert!((period.estimated_cost_usd.unwrap() - 0.00027).abs() < 1e-12);
    }

    fn statusline_quota(session: &str, weekly: &str) -> Vec<QuotaWindow> {
        statusline_report(session, weekly).windows
    }

    fn statusline_report(session: &str, weekly: &str) -> QuotaReport {
        let payload = json!({
            "plan_tier": "Pro",
            "quota": {
                "gemini-5h": {"remaining_fraction": 0.86, "reset_time": session},
                "gemini-weekly": {"remaining_fraction": 0.59, "reset_time": weekly},
                "3p-5h": {"remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z"}
            }
        });
        super::super::mapper::parse_statusline(&serde_json::to_vec(&payload).unwrap())
            .unwrap()
            .1
    }

    fn cli_weekly_quota(reset: &str, separate: bool) -> QuotaReport {
        let mut groups = vec![json!({
            "description": "Models within this group: Gemini 4 Neon, Gemini 4 Argon",
            "buckets": [{
                "id": "gemini-weekly", "remaining_fraction": 0.75, "reset_time": reset
            }]
        })];
        if separate {
            groups.push(json!({
                "buckets": [{
                    "id": "gemini-argon-wtu-weekly", "remaining_fraction": 0.5, "reset_time": reset
                }]
            }));
        }
        parse_cli_quota_summary(
            &serde_json::to_vec(&json!({
                "status": "SUCCESS", "num_turns": 0, "conversation_id": "",
                "command": {"name": "usage", "data": {"groups": groups}}
            }))
            .unwrap(),
        )
        .unwrap()
    }

    fn event(timestamp: DateTime<Utc>, model: &str, count: u64) -> LocalEvent {
        LocalEvent {
            timestamp,
            model: model.into(),
            source: "Antigravity App",
            tokens: TokenBreakdown {
                input: count,
                cache_read: 0,
                cache_write_5m: 0,
                cache_write_1h: 0,
                cache_write_12h: 0,
                output: 0,
                speed: RequestSpeed::Standard,
            },
            total: count,
            cache_usage: Some((0, count)),
            pricing_complete: true,
        }
    }

    fn assert_limit(period: &UsagePeriod, percent: f64) {
        assert_eq!(period.quota_used_percent, Some(percent));
        let expected = period.estimated_cost_usd.unwrap() / (percent / 100.0);
        assert!((period.estimated_limit_usd.unwrap() - expected).abs() < 1e-12);
        assert!(period.reference_limit_usd.is_none());
    }

    fn assert_reference(period: &UsagePeriod, percent: f64) {
        assert!(!period.estimate_complete);
        assert_eq!(period.quota_used_percent, Some(percent));
        assert!(period.estimated_limit_usd.is_none());
        assert!(period.estimated_cost_usd.unwrap() > 0.0);
        let expected = period.estimated_cost_usd.unwrap() / (percent / 100.0);
        assert!((period.reference_limit_usd.unwrap() - expected).abs() < 1e-10);
    }

    #[test]
    fn native_hydrogen_thinking_aliases_use_standard_list_price() {
        let timestamp = time("2026-12-03T12:00:00Z");
        let now = timestamp + Duration::seconds(1);
        let window = Window {
            start: timestamp - Duration::days(1),
            reset: timestamp + Duration::days(6),
        };
        let events = [
            "gemini-4-hydrogen-high",
            "gemini-4-hydrogen-tiered-high",
            "gemini-4-hydrogen-tiered-xhigh",
            "gemini-4-hydrogen-tiered",
        ]
        .into_iter()
        .map(|model| LocalEvent {
            timestamp,
            model: model.into(),
            source: "Antigravity App",
            tokens: TokenBreakdown {
                input: 100_000,
                cache_read: 150_000,
                output: 50_000,
                ..TokenBreakdown::default()
            },
            total: 300_000,
            cache_usage: Some((150_000, 250_000)),
            pricing_complete: true,
        })
        .collect();
        let usage = aggregate(
            native(events),
            now,
            &PRICING,
            None,
            true,
            &mut [Week::new(window)],
            false,
        );
        let daily = usage.last_30_days.unwrap();
        assert_eq!(daily.tokens, 1_200_000);
        assert!(!daily.estimate_complete);
        assert_eq!(daily.unknown_models, ["gemini-4-hydrogen-tiered"]);
        assert!((daily.estimated_cost_usd.unwrap() - 1.60875).abs() < 1e-12);
        let week = &usage.weekly_cycles[0];
        assert_eq!(week.usage.tokens, 900_000);
        assert!(week.usage.estimate_complete);
        let model = &week.model_usage.as_ref().unwrap()[0];
        assert_eq!(model.model, "gemini-4-hydrogen");
        assert_eq!(model.request_count, Some(3));
    }

    #[test]
    fn native_helium_and_short_gemini_names_normalize_and_count_in_gemini_pool() {
        let timestamp = time("2026-12-20T12:00:00Z");
        let now = timestamp + Duration::seconds(1);
        let window = Window {
            start: timestamp - Duration::days(1),
            reset: timestamp + Duration::days(6),
        };
        let events = [
            "gemini-helium",
            "Gemini Helium (XHigh)",
            "gemini-helium-minimal",
            "Gemini Neon (High)",
        ]
        .into_iter()
        .map(|model| LocalEvent {
            timestamp,
            model: model.into(),
            source: "Antigravity App",
            tokens: TokenBreakdown {
                input: 1_000_000,
                cache_read: 0,
                output: 0,
                ..TokenBreakdown::default()
            },
            total: 1_000_000,
            cache_usage: Some((0, 1_000_000)),
            pricing_complete: true,
        })
        .collect();
        let usage = aggregate(
            native(events),
            now,
            &PRICING,
            None,
            true,
            &mut [Week::new(window)],
            false,
        );
        let daily = usage.last_30_days.unwrap();
        assert_eq!(daily.tokens, 4_000_000);
        assert!(daily.estimate_complete);
        assert!((daily.estimated_cost_usd.unwrap() - 7.5).abs() < 1e-12);
        let week = &usage.weekly_cycles[0];
        assert_eq!(week.usage.tokens, 4_000_000);
        assert!(week.usage.estimate_complete);
        let models = week.model_usage.as_ref().unwrap();
        let helium = models.iter().find(|m| m.model == "gemini-helium").unwrap();
        assert_eq!(helium.request_count, Some(3));
        assert!((helium.cost_usd.unwrap() - 4.5).abs() < 1e-12);
        let neon = models.iter().find(|m| m.model == "gemini-4-neon").unwrap();
        assert_eq!(neon.request_count, Some(1));
        assert!((neon.cost_usd.unwrap() - 3.0).abs() < 1e-12);
    }

    #[test]
    fn projects_local_usage_and_quota_into_real_windows_without_merging_pools() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let now: DateTime<Utc> = "2026-11-27T20:00:00Z".parse().unwrap();
        let reset = now + Duration::hours(1);
        let start = reset - Duration::days(7);
        let prior = json!({"start": start - Duration::days(7), "reset": start});
        storage
            .record_usage_events(LEGACY_WINDOW_LEDGER, "", 1, &[prior], |window| {
                log_usage::usage_event_key(&window["reset"])
            })
            .unwrap();
        let deadline = reset.to_rfc3339();
        let quotas = statusline_quota(&deadline, &deadline);
        let usage = update_usage(
            &storage,
            native(vec![
                event(start - Duration::seconds(1), "gemini-3.1-pro", 500),
                event(start, "gemini-3.1-pro", 100),
                event(reset - Duration::hours(5), "Gemini 3.1 Pro (High)", 3),
                event(now, "gemini-3.7-flash", 7),
                event(now, "Claude Sonnet 4.6 (Thinking)", 31),
                event(now, "", 19),
                event(now, "gemini-4-argon", 10),
                event(now + Duration::seconds(1), "gemini-3.1-pro", 999),
            ]),
            now,
            &PRICING,
            &quotas,
            ArgonPools::default(),
        )
        .unwrap();
        assert_eq!(usage.last_30_days.as_ref().unwrap().tokens, 670);
        let session = usage.session_cycle.unwrap();
        assert_eq!(session.tokens, 10);
        assert_eq!(session.quota_used_percent, Some(14.0));
        let week = usage.weekly_cycle.unwrap();
        assert_eq!(week.tokens, 110);
        assert_eq!(week.quota_used_percent, Some(41.0));
        for period in [&session, &week] {
            assert!(!period.estimate_complete);
            assert!(period.estimated_limit_usd.is_none());
        }
        assert_eq!(week, usage.weekly_cycles[0].usage);
        assert_eq!(usage.weekly_cycles.len(), 2);
        let models = usage.weekly_cycles[0].model_usage.as_ref().unwrap();
        assert_eq!(models[0].request_count, Some(2));
        assert_eq!(usage.weekly_cycles[1].usage.tokens, 500);
        assert_eq!(usage.weekly_cycles[1].ended_at, Some(start));
        assert_eq!(usage.weekly_cycles[1].usage.quota_used_percent, None);
        assert_eq!(usage.weekly_cycles[1].usage.estimated_limit_usd, None);
        assert_eq!(usage.weekly_cycles[1].usage.reference_limit_usd, None);
    }

    #[test]
    fn unresolved_models_only_affect_dates_and_windows_that_contain_them() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let now = time("2026-12-03T12:00:00Z");
        let quotas = statusline_quota("2026-12-03T13:00:00Z", "2026-12-08T06:00:00Z");
        let observe = |age| {
            update_usage(
                &storage,
                native(vec![
                    event(now, "gemini-4-neon", 80),
                    event(now - age, "", 25),
                ]),
                now,
                &PRICING,
                &quotas,
                ArgonPools::default(),
            )
            .unwrap()
        };
        let old = observe(Duration::days(40));
        assert!(old.last_30_days.unwrap().estimate_complete);
        assert_limit(&old.session_cycle.unwrap(), 14.0);
        assert_limit(&old.weekly_cycle.unwrap(), 41.0);

        let earlier = observe(Duration::days(1));
        assert!(earlier.today.unwrap().estimate_complete);
        assert!(!earlier.yesterday.unwrap().estimate_complete);
        assert_limit(&earlier.session_cycle.unwrap(), 14.0);
        let week = earlier.weekly_cycle.unwrap();
        assert_eq!(week.tokens, 80);
        assert!(!week.estimate_complete);
        assert!(week.estimated_limit_usd.is_none());
    }

    #[test]
    fn native_conflict_marks_only_its_day_and_week_and_blocks_a_stale_receipt() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let reset = time("2026-12-07T12:00:00Z");
        let prior = reset - Duration::hours(2);
        let request = || event(prior, "gemini-4-neon", 100);
        let report = statusline_quota("1970-01-01T00:00:00Z", &reset.to_rfc3339());
        let observe = |at, quotas: &[QuotaWindow], events| {
            update_usage(
                &storage,
                native(events),
                at,
                &PRICING,
                quotas,
                ArgonPools::default(),
            )
            .unwrap()
        };
        observe(prior, &report, vec![request()]);
        let now = prior + Duration::days(2);
        let report = statusline_quota("2026-12-09T11:00:00Z", "2026-12-14T12:00:00Z");
        let gap = LocalEvent {
            pricing_complete: false,
            cache_usage: None,
            ..event(prior + Duration::minutes(1), "", 0)
        };
        let usage = observe(
            now,
            &report,
            vec![request(), gap, event(now, "gemini-4-neon", 80)],
        );
        assert!(usage.today.unwrap().estimate_complete);
        assert_limit(&usage.session_cycle.unwrap(), 14.0);
        assert_limit(&usage.weekly_cycle.unwrap(), 41.0);
        let old = &usage.weekly_cycles[1];
        assert_eq!(old.usage.tokens, 100);
        assert!(!old.usage.estimate_complete);
        assert!(old.usage.quota_used_percent.is_none());
        assert!(old.usage.reference_limit_usd.is_none());
        assert_eq!(old.model_usage.as_ref().unwrap()[0].request_count, Some(1));
        let month = usage.last_30_days.unwrap();
        assert_eq!(month.tokens, 180);
        assert!(!month.estimate_complete);
        assert!(month.unknown_models.is_empty());
    }

    #[test]
    fn quota_limits_require_positive_usage_and_complete_pricing() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let pricing = &*PRICING;
        let now = time("2026-12-03T12:00:00Z");
        let observe = |session, weekly, events| {
            let mut quotas = statusline_quota("2026-12-03T13:00:00Z", "2026-12-08T06:00:00Z");
            quotas[0].used_percent = session;
            quotas[1].used_percent = weekly;
            update_usage(
                &storage,
                native(events),
                now,
                pricing,
                &quotas,
                ArgonPools::default(),
            )
            .unwrap()
        };
        let priced = || event(now, "gemini-4-neon", 100_000);
        let clamped = observe(-1.0, 101.0, vec![priced()]);
        let session = clamped.session_cycle.unwrap();
        assert_eq!(session.quota_used_percent, Some(0.0));
        assert_eq!(session.estimated_limit_usd, None);
        assert_limit(&clamped.weekly_cycle.unwrap(), 100.0);

        let zero = observe(12.5, 0.0, vec![priced()]);
        let mut session = zero.session_cycle.unwrap();
        assert_limit(&session, 12.5);
        let week = zero.weekly_cycle.unwrap();
        assert_eq!(week.quota_used_percent, Some(0.0));
        assert_eq!(week.estimated_limit_usd, None);
        session.estimated_cost_usd = Some(0.0);
        apply_quota(&mut session, Some(12.5));
        assert_eq!(session.estimated_limit_usd, None);

        let mut unpriced = priced();
        unpriced.pricing_complete = false;
        let partial = observe(25.0, 25.0, vec![priced(), unpriced]);
        let session = partial.session_cycle.unwrap();
        assert_reference(&session, 25.0);
        let mut week = partial.weekly_cycle.unwrap();
        assert_reference(&week, 25.0);
        for progress in [None, Some(0.0), Some(-1.0), Some(101.0), Some(f64::NAN)] {
            apply_quota(&mut week, progress);
            assert_eq!(week.reference_limit_usd, None);
        }
        for cost in [None, Some(0.0), Some(-1.0), Some(f64::INFINITY)] {
            week.estimated_cost_usd = cost;
            apply_quota(&mut week, Some(41.0));
            assert_eq!(week.reference_limit_usd, None);
        }
    }

    #[test]
    fn partial_gemini_cycles_keep_distinct_references_across_reset_and_disconnect() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.db");
        let reset = time("2026-12-07T12:00:00Z");
        let now = reset + Duration::days(3);
        let observe = |at, quotas: &[QuotaWindow], events| {
            update_usage(
                &Storage::open(&path).unwrap(),
                Observations {
                    incomplete: true,
                    ..native(events)
                },
                at,
                &PRICING,
                quotas,
                ArgonPools::default(),
            )
            .unwrap()
        };
        let prior = || event(reset - Duration::seconds(1), "gemini-4-neon", 110_000);
        let mut report = statusline_quota("1970-01-01T00:00:00Z", &reset.to_rfc3339());
        report
            .iter_mut()
            .find(|q| q.id == WEEKLY_STORAGE_KEY)
            .unwrap()
            .used_percent = 93.0;
        let open = observe(prior().timestamp, &report, vec![prior()]);
        assert_reference(&open.weekly_cycle.unwrap(), 93.0);

        let report = statusline_quota("2026-12-10T14:00:00Z", "2026-12-14T12:00:00Z");
        let current = observe(
            now,
            &report,
            vec![prior(), event(now, "gemini-4-neon", 70_000)],
        );
        assert_reference(&current.session_cycle.unwrap(), 14.0);
        assert_reference(&current.weekly_cycle.unwrap(), 41.0);
        assert_reference(&current.weekly_cycles[0].usage, 41.0);
        assert_reference(&current.weekly_cycles[1].usage, 93.0);
        let offline = observe(now, &[], vec![prior()]);
        assert!(offline.session_cycle.is_none() && offline.weekly_cycle.is_none());
        assert_eq!(offline.weekly_cycles, current.weekly_cycles[1..]);

        // A revoked last observation leaves no usable subtotal. Do not
        // resurrect it from history or discard the archive on a failed scan.
        let revoked = observe(now, &[], Vec::new());
        assert!(revoked.weekly_cycles.is_empty());
        let replay = observe(now, &[], vec![prior()]);
        assert_eq!(replay.weekly_cycles, offline.weekly_cycles);
    }

    fn weekly_pair(reset: Option<DateTime<Utc>>, gemini: f64, claude: f64) -> [QuotaWindow; 2] {
        let quota = |id: &str, used_percent| QuotaWindow {
            id: id.into(),
            label: id.into(),
            used_percent,
            resets_at: reset,
            period_seconds: 604_800,
            format: QuotaFormat::Percent,
            used_value: None,
            limit_value: None,
            unit: None,
            estimated: false,
            source_note: None,
        };
        [
            quota(WEEKLY_STORAGE_KEY, gemini),
            quota("claudeWeekly", claude),
        ]
    }

    fn aligned_history(storage: &Storage) -> Vec<WeeklyQuotaCycle> {
        let history = storage.load_antigravity_quota_history().unwrap();
        let local = storage
            .load_reset_cycles("antigravity", "", WEEKLY_STORAGE_KEY)
            .unwrap();
        let mut gemini = history
            .iter()
            .filter(|row| row.quota_id == WEEKLY_STORAGE_KEY);
        for row in local {
            let quota = gemini.next().unwrap();
            assert_eq!(row.cycle.started_at, quota.started_at);
            assert_eq!(row.cycle.scheduled_reset_at, quota.scheduled_reset_at);
            assert_eq!(row.cycle.ended_at, quota.ended_at);
            assert!(quota.started_at < quota.ended_at.unwrap_or(quota.scheduled_reset_at));
        }
        assert!(gemini.next().is_none());
        history
    }

    #[test]
    fn same_timer_cuts_are_half_open_per_pool_even_in_one_five_minute_bucket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        let at = |s| time("2026-12-03T12:00:00Z") + Duration::seconds(s);
        let reset = at(0) + Duration::days(3);
        let observe = |s, shift, gemini, claude| {
            let storage = Storage::open(&path).unwrap();
            let usage = update_usage(
                &storage,
                native(vec![
                    event(at(5), "gemini-4-neon", 10),
                    event(at(5), ARGON_MODEL, 1),
                    event(at(20), "gemini-4-neon", 20),
                    event(at(29), ARGON_MODEL, 2),
                    event(at(30), "gemini-4-neon", 30),
                    event(at(40), ARGON_MODEL, 3),
                ]),
                at(s),
                &PRICING,
                &weekly_pair(Some(reset + Duration::minutes(shift)), gemini, claude),
                ArgonPools {
                    weekly: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
            (usage, aligned_history(&storage))
        };
        observe(0, 0, 7.0, 54.0);
        let (_, before) = observe(10, 5, 5.0, 52.0);
        assert_eq!(before.len(), 2);
        let (zero, first) = observe(20, 0, 0.0, 42.0);
        assert_eq!(zero.weekly_cycle.unwrap().tokens, 20);
        assert_eq!(first.len(), 4);
        let claude = first
            .iter()
            .find(|r| r.quota_id == "claudeWeekly" && r.ended_at.is_some())
            .unwrap();
        assert_eq!(claude.ended_at, Some(at(10)));
        assert_eq!(claude.last_observed_at, at(10));
        assert_eq!(claude.last_observed_used_percent, 52.0);
        observe(30, -1, 30.0, 50.0);
        let (second, history) = observe(40, 1, 20.0, 48.0);
        let rows = &second.weekly_cycles;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].ended_at, Some(at(20)));
        assert_eq!(rows[2].scheduled_reset_at, reset + Duration::minutes(5));
        assert_neon_argon_week(&rows[2], (10, 1), (1, 1));
        assert_eq!(rows[1].started_at, at(20));
        assert_eq!(rows[1].ended_at, Some(at(30)));
        assert_neon_argon_week(&rows[1], (20, 1), (2, 1));
        assert_eq!(rows[0].started_at, at(30));
        assert_neon_argon_week(&rows[0], (30, 1), (3, 1));
        let old = history
            .iter()
            .find(|r| r.quota_id == WEEKLY_STORAGE_KEY && r.ended_at == Some(at(20)))
            .unwrap();
        assert_eq!(
            (old.last_observed_at, old.last_observed_used_percent),
            (at(10), 5.0)
        );
        assert_limit(&rows[1].usage, 30.0);
        assert_limit(&rows[0].usage, 20.0);
        let (continued, next) = observe(50, 0, 27.0, 47.0);
        assert_eq!(next.len(), 5);
        assert_eq!(continued.weekly_cycles[0].started_at, at(30));
        assert_limit(continued.weekly_cycle.as_ref().unwrap(), 27.0);
        assert_eq!(observe(35, 0, 0.0, 0.0).1, next);
        assert_eq!(observe(55, -6, 0.0, 0.0).1, next);
        // Even a forward shift can have a nominal start earlier than both
        // manual cuts. Do not send the newest usage back to the first segment.
        let (shifted, _) = observe(60, 10, 28.0, 48.0);
        assert_eq!(shifted.weekly_cycles[0].started_at, at(30));
        assert_eq!(
            shifted.weekly_cycles[0].scheduled_reset_at,
            reset + Duration::minutes(10)
        );
        assert_eq!(shifted.weekly_cycles[1..], rows[1..]);
    }

    #[test]
    fn idle_closes_only_an_unexpired_material_reading_and_never_reopens_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        let at = |s| time("2026-12-03T12:00:00Z") + Duration::seconds(s);
        let reset = Some(at(0) + Duration::days(1));
        let read = |s, deadline, g, c| {
            let storage = Storage::open(&path).unwrap();
            let usage = update_usage(
                &storage,
                native(vec![
                    event(at(0), "gemini-4-neon", 100),
                    event(at(5), "gemini-4-neon", 200),
                ]),
                at(s),
                &PRICING,
                &weekly_pair(deadline, g, c),
                ArgonPools::default(),
            )
            .unwrap();
            (usage, aligned_history(&storage))
        };
        let (_, prior) = read(0, reset, 5.0, 4.0);
        assert_eq!(read(1, None, 1.0, 0.0).1, prior);
        read(2, reset, 5.0, 80.0);
        let (idle, closed) = read(5, None, 0.0, 0.0);
        assert!(idle.weekly_cycle.is_none());
        assert_eq!(idle.weekly_cycles[0].usage.tokens, 100);
        assert_eq!(closed.len(), 2);
        assert!(closed
            .iter()
            .all(|row| row.ended_at == Some(at(5)) && row.last_observed_at == at(2)));
        assert_eq!(closed[0].last_observed_used_percent, 80.0);
        assert_eq!(closed[1].last_observed_used_percent, 5.0);
        assert_eq!(read(4, reset, 80.0, 80.0).1, closed);
        assert_eq!(read(6, None, 0.0, 0.0).1, closed);
        let (resumed, history) = read(7, reset, 2.0, 1.0);
        assert_eq!(history.len(), 4);
        assert_eq!(resumed.weekly_cycles[0].started_at, at(5));
        assert_eq!(resumed.weekly_cycle.unwrap().tokens, 200);
        assert_eq!(resumed.weekly_cycles[1].usage.tokens, 100);
        assert_eq!(read(8, reset, 0.0, 0.0).1.len(), 4);
    }

    #[test]
    fn only_gemini_events_inside_a_long_nonzero_gap_make_the_estimate_partial() {
        for seconds in [600, 601] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("usage.db");
            let at = |s| time("2026-12-03T12:00:00Z") + Duration::seconds(s);
            let reset = Some(at(0) + Duration::days(1));
            let read = |s, percent, backfill| {
                let storage = Storage::open(&path).unwrap();
                let mut events = vec![
                    event(at(-1), "gemini-4-neon", 100),
                    event(at(0), "gemini-4-neon", 200),
                    event(at(1), "claude-sonnet-4-6", 300),
                    event(at(seconds + 1), "gemini-4-neon", 400),
                ];
                if backfill {
                    events.push(event(at(seconds), "gemini-4-neon", 500));
                }
                let usage = update_usage(
                    &storage,
                    native(events),
                    at(s),
                    &PRICING,
                    &weekly_pair(reset, percent, 40.0),
                    ArgonPools::default(),
                )
                .unwrap();
                aligned_history(&storage);
                usage
            };
            read(0, 70.0, false);
            let plain = read(seconds, 55.0, false);
            assert_limit(&plain.weekly_cycles[1].usage, 70.0);
            assert_limit(&plain.weekly_cycles[0].usage, 55.0);
            assert_eq!(plain.weekly_cycles[0].usage.tokens, 200);
            let later = read(seconds + 1, 56.0, false);
            assert_limit(later.weekly_cycle.as_ref().unwrap(), 56.0);
            let filled = read(seconds + 2, 57.0, true);
            assert_eq!(filled.weekly_cycles[1].usage.tokens, 100);
            assert_limit(&filled.weekly_cycles[1].usage, 70.0);
            assert_eq!(filled.weekly_cycles[0].usage.tokens, 1100);
            if seconds > 600 {
                assert_reference(&filled.weekly_cycles[0].usage, 57.0);
                let replay = read(seconds + 3, 20.0, true);
                // The new open segment has no requests yet, so it is not published.
                let closed = replay
                    .weekly_cycles
                    .iter()
                    .find(|row| row.started_at == at(0))
                    .unwrap();
                assert_eq!(closed.ended_at, Some(at(seconds + 2)));
                assert_eq!(closed.usage.tokens, 1100);
                assert_reference(&closed.usage, 57.0);
            } else {
                assert_limit(&filled.weekly_cycles[0].usage, 57.0);
            }
        }
    }

    #[test]
    fn disconnected_replay_requires_progress_through_the_last_request() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let reset = time("2026-12-07T12:00:00Z");
        let first = reset - Duration::hours(4);
        let second = first + Duration::hours(1);
        let last = second + Duration::hours(1);
        let report = statusline_quota("1970-01-01T00:00:00Z", &reset.to_rfc3339());
        let observe = |now, quotas: &[QuotaWindow], requests: &[DateTime<Utc>]| {
            update_usage(
                &storage,
                Observations {
                    incomplete: true,
                    ..native(
                        requests
                            .iter()
                            .map(|&at| event(at, "gemini-4-neon", 100))
                            .collect(),
                    )
                },
                now,
                &PRICING,
                quotas,
                ArgonPools::default(),
            )
            .unwrap()
        };
        observe(first, &report, &[first]);
        // Same rounded percentage and amount, but a later confirmed cutoff.
        observe(second, &report, &[first]);
        let earlier = second - Duration::seconds(1);
        observe(last, &[], &[first, earlier]);
        let closed = observe(reset, &[], &[first, earlier]);
        assert_reference(&closed.weekly_cycles[0].usage, 41.0);
        let late = observe(reset, &[], &[first, earlier, last]);
        let period = &late.weekly_cycles[0].usage;
        assert_eq!(period.tokens, 300);
        assert_eq!(period.quota_used_percent, None);
        assert_eq!(period.reference_limit_usd, None);
        storage
            .save_antigravity_quota_history(&[WeeklyQuotaCycle {
                quota_id: WEEKLY_STORAGE_KEY.into(),
                started_at: reset - Duration::weeks(1),
                scheduled_reset_at: reset,
                ended_at: None,
                last_observed_at: last,
                last_observed_used_percent: 63.0,
            }])
            .unwrap();
        let corrected = observe(reset, &[], &[first, earlier, last]);
        assert_reference(&corrected.weekly_cycles[0].usage, 63.0);
    }

    #[test]
    fn legacy_coverage_at_reset_only_preserves_the_same_priced_subtotal() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let reset = time("2026-12-07T12:00:00Z");
        let at = reset - Duration::hours(1);
        let observe = |now, quotas: &[QuotaWindow], tokens| {
            update_usage(
                &storage,
                Observations {
                    incomplete: true,
                    ..native(vec![event(at, "gemini-4-neon", tokens)])
                },
                now,
                &PRICING,
                quotas,
                ArgonPools::default(),
            )
            .unwrap()
        };
        let mut report = statusline_quota("1970-01-01T00:00:00Z", &reset.to_rfc3339());
        report
            .iter_mut()
            .find(|q| q.id == WEEKLY_STORAGE_KEY)
            .unwrap()
            .used_percent = 93.0;
        observe(at, &report, 100);
        // This fixture predates the independent quota receipt ledger.
        storage.save_antigravity_quota_history(&[]).unwrap();
        let mut old = storage
            .load_reset_cycles("antigravity", "", WEEKLY_STORAGE_KEY)
            .unwrap();
        old[0].cycle.ended_at = Some(reset);
        old[0].cycle.usage.reference_limit_usd = None;
        old[0].recovery.covered_until = reset;
        old[0].recovery.cutoff_is_quota_observation = false;
        storage
            .save_reset_cycles("antigravity", "", WEEKLY_STORAGE_KEY, &old)
            .unwrap();
        assert_reference(&observe(reset, &[], 100).weekly_cycles[0].usage, 93.0);
        let changed = observe(reset, &[], 110);
        assert_eq!(changed.weekly_cycles[0].usage.tokens, 110);
        assert_eq!(changed.weekly_cycles[0].usage.quota_used_percent, None);
        assert_eq!(changed.weekly_cycles[0].usage.reference_limit_usd, None);
    }

    #[test]
    fn pre_upgrade_open_week_scan_cannot_authorize_late_charges() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let reset = time("2026-12-07T12:00:00Z");
        let first = reset - Duration::hours(3);
        let read = |at, quotas: &[QuotaWindow], incomplete, events| {
            update_usage(
                &storage,
                Observations {
                    incomplete,
                    ..native(events)
                },
                at,
                &PRICING,
                quotas,
                ArgonPools::default(),
            )
            .unwrap()
        };
        let report = statusline_quota("1970-01-01T00:00:00Z", &reset.to_rfc3339());
        let request = |time| event(time, "gemini-4-neon", 100);
        read(first, &report, false, vec![request(first)]);
        let mut legacy = storage
            .load_reset_cycles("antigravity", "", WEEKLY_STORAGE_KEY)
            .unwrap();
        assert!(legacy[0].cycle.usage.estimate_complete);
        assert!(legacy[0].cycle.ended_at.is_none());
        legacy[0].recovery.covered_until = first + Duration::hours(2);
        legacy[0].recovery.cutoff_is_quota_observation = false;
        storage
            .save_reset_cycles("antigravity", "", WEEKLY_STORAGE_KEY, &legacy)
            .unwrap();

        let backfill = vec![request(first), request(first + Duration::hours(1))];
        let result = read(reset, &[], true, backfill);
        let period = &result.weekly_cycles[0].usage;
        assert_eq!(period.tokens, 200);
        assert_eq!(period.quota_used_percent, None);
        assert_eq!(period.reference_limit_usd, None);
    }

    #[test]
    fn missing_progress_requires_matching_closed_gemini_history_covering_all_usage() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let reset = time("2026-12-07T12:00:00Z");
        let start = reset - Duration::weeks(1);
        let at = reset - Duration::hours(1);
        let legacy = json!({"start": start, "reset": reset});
        storage
            .record_usage_events(LEGACY_WINDOW_LEDGER, "", 1, &[legacy], |row| {
                log_usage::usage_event_key(&row["reset"])
            })
            .unwrap();
        let observation = WeeklyQuotaCycle {
            quota_id: WEEKLY_STORAGE_KEY.into(),
            started_at: start,
            scheduled_reset_at: reset,
            ended_at: None,
            last_observed_at: at,
            last_observed_used_percent: 93.0,
        };
        let observe = |timestamp| {
            let mut history = update_usage(
                &storage,
                Observations {
                    incomplete: true,
                    ..native(vec![event(timestamp, "gemini-4-neon", 100)])
                },
                reset,
                &PRICING,
                &[],
                ArgonPools::default(),
            )
            .unwrap();
            history.weekly_cycles.pop().unwrap().usage
        };
        storage
            .save_antigravity_quota_history(&[
                WeeklyQuotaCycle {
                    quota_id: "claudeWeekly".into(),
                    ..observation.clone()
                },
                WeeklyQuotaCycle {
                    started_at: reset,
                    ..observation.clone()
                },
                WeeklyQuotaCycle {
                    scheduled_reset_at: reset + Duration::weeks(1),
                    ended_at: Some(reset),
                    ..observation.clone()
                },
                WeeklyQuotaCycle {
                    ended_at: Some(at),
                    ..observation.clone()
                },
                WeeklyQuotaCycle {
                    last_observed_at: reset,
                    ..observation.clone()
                },
            ])
            .unwrap();
        let absent = observe(at);
        assert_eq!(absent.quota_used_percent, None);
        assert_eq!(absent.reference_limit_usd, None);
        storage
            .save_antigravity_quota_history(&[observation])
            .unwrap();
        assert_reference(&observe(at), 93.0);
        let late = observe(at + Duration::seconds(1));
        assert_eq!(late.quota_used_percent, None);
        assert_eq!(late.reference_limit_usd, None);
    }

    #[test]
    fn argon_requires_same_week_evidence_after_the_migration() {
        let migration = DateTime::from_timestamp(ARGON_SHARED_FIRST_UTC_DAY, 0).unwrap();
        let now = migration + Duration::hours(2);
        let start = migration - Duration::hours(2);
        let window = Window {
            start,
            reset: migration + Duration::hours(3),
        };
        let prior = Window {
            start: start - Duration::days(7),
            reset: start,
        };
        let mut weeks = vec![Week::new(prior), Week::new(window)];
        weeks[0].ended_at = Some(prior.reset);
        weeks.last_mut().unwrap().observe_argon(Some(true), now);
        let mut usage = aggregate(
            native(vec![
                event(prior.start, "gemini-4-neon", 20),
                event(start, "gemini-4-argon", 30),
                event(migration - Duration::seconds(1), "gemini-4-argon", 50),
                event(migration, "Gemini 4 Argon (High)", 70),
            ]),
            now,
            &PRICING,
            Some((window, 2.0)),
            true,
            &mut weeks,
            true,
        );
        publish_weeks(&mut usage, Some(1.0));
        assert_eq!(usage.last_30_days.unwrap().tokens, 170);
        assert_eq!(usage.session_cycle.unwrap().tokens, 70);
        assert_eq!(usage.weekly_cycle.unwrap().tokens, 70);
        assert_eq!(usage.weekly_cycles[1].usage.tokens, 20);

        let mut weeks = [Week::new(window)];
        weeks[0].ended_at = Some(window.reset);
        let mut closed = aggregate(
            native(vec![
                event(migration, "gemini-4-argon", 70),
                event(migration, "gemini-4-neon", 20),
            ]),
            window.reset,
            &PRICING,
            None,
            false,
            &mut weeks,
            false,
        );
        publish_weeks(&mut closed, None);
        assert_eq!(closed.last_30_days.unwrap().tokens, 90);
        assert_eq!(closed.weekly_cycles[0].usage.tokens, 20);
    }

    fn assert_neon_argon_week(cycle: &ResetCycleUsage, neon: (u64, u64), argon: (u64, u64)) {
        assert_eq!(cycle.usage.tokens, neon.0 + argon.0);
        assert!(cycle.usage.estimate_complete);
        let expected_cost = (neon.0 as f64 * 3.0 + argon.0 as f64 * 4.0) / 1_000_000.0;
        assert!((cycle.usage.estimated_cost_usd.unwrap() - expected_cost).abs() < 1e-12);
        let models = cycle.model_usage.as_ref().unwrap();
        assert_eq!(models.len(), 2);
        for (name, (tokens, requests), rate) in
            [("gemini-4-neon", neon, 3.0), (ARGON_MODEL, argon, 4.0)]
        {
            let row = models.iter().find(|row| row.model == name).unwrap();
            assert_eq!(row.total_tokens, tokens);
            assert_eq!(row.request_count, Some(requests));
            assert!(row.cost_complete);
            assert!((row.cost_usd.unwrap() - tokens as f64 * rate / 1_000_000.0).abs() < 1e-12);
        }
    }

    #[test]
    fn attested_weekly_argon_survives_expiry_and_reopen_with_deduplicated_replay() {
        let directory = tempfile::tempdir().unwrap();
        let home = &directory.path().canonicalize().unwrap();
        let db = home.join("usage.db");
        let storage = Storage::open(&db).unwrap();
        let reset = "2026-12-08T06:00:00Z";
        let attested = time("2026-12-03T12:00:00Z");
        let report = cli_weekly_quota(reset, false);
        let pricing = &*PRICING;
        let line = |step, timestamp: DateTime<Utc>, model, tokens| {
            json!({
                "type": "PLANNER_RESPONSE", "status": "DONE",
                "step_index": step, "created_at": timestamp, "model": model,
                "input_tokens": tokens, "cache_read_tokens": 0, "output_tokens": 0
            })
            .to_string()
        };
        let write = |root: &str, lines: &[&str]| {
            let path = home.join(root).join(
                "brain/deadbeef-abcd-1234-abcd-000000000001/.system_generated/logs/transcript.jsonl",
            );
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, lines.join("\n")).unwrap();
        };
        let neon = line(1, attested, "gemini-4-neon", 20);
        let argon = line(2, attested, ARGON_MODEL, 70);
        let app = ".gemini/antigravity";
        let copy = ".gemini/antigravity-ide";
        write(app, &[&neon, &argon]);
        let observe = |storage: &Storage, now, report: &QuotaReport| {
            update_usage(
                storage,
                native(native_usage::scan_home(storage, Some(home)).unwrap()),
                now,
                pricing,
                &report.windows,
                report.shared_argon,
            )
            .unwrap()
        };

        let current = observe(&storage, attested, &report);
        assert_neon_argon_week(&current.weekly_cycles[0], (20, 1), (70, 1));
        assert_eq!(current.weekly_cycle.unwrap().quota_used_percent, Some(25.0));

        let unconfirmed_at = attested + Duration::hours(1);
        let unconfirmed = line(3, unconfirmed_at, ARGON_MODEL, 900);
        write(app, &[&neon, &argon, &unconfirmed]);
        let expired = observe(&storage, time(reset), &QuotaReport::default());
        assert!(expired.weekly_cycle.is_none());
        assert_eq!(expired.last_30_days.unwrap().tokens, 990);
        drop(storage);

        let storage = Storage::open(&db).unwrap();
        let rows = storage
            .load_reset_cycles("antigravity", "", WEEKLY_STORAGE_KEY)
            .unwrap();
        assert_eq!(rows.len(), 1);
        let history = &rows[0].cycle;
        assert_eq!(history.ended_at, Some(time(reset)));
        assert_limit(&history.usage, 25.0);
        assert_neon_argon_week(history, (20, 1), (70, 1));

        // A later import can add evidence-backed events, but copies and
        // already-replayed events do not increase either request count.
        let late_argon = line(4, attested - Duration::minutes(1), ARGON_MODEL, 30);
        let late_neon = line(5, unconfirmed_at, "gemini-4-neon", 11);
        write(app, &[&neon, &argon, &unconfirmed, &late_argon, &late_neon]);
        write(copy, &[&argon, &late_argon, &late_neon]);
        let replay = observe(&storage, time(reset), &QuotaReport::default());
        assert_neon_argon_week(&replay.weekly_cycles[0], (31, 2), (100, 2));
        // The newly attributed Neon request is later than the last quota
        // reading. Preserve the model totals, not the outdated extrapolation.
        assert_eq!(replay.weekly_cycles[0].usage.quota_used_percent, None);
        assert_eq!(replay.weekly_cycles[0].usage.estimated_limit_usd, None);
        assert_eq!(replay.weekly_cycles[0].usage.reference_limit_usd, None);
        std::fs::remove_dir_all(home.join(".gemini")).unwrap();
        let retained = observe(&storage, time(reset), &QuotaReport::default());
        assert_eq!(retained.weekly_cycles, replay.weekly_cycles);
    }

    #[test]
    fn same_week_argon_evidence_distinguishes_missing_and_separate_reports() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let pricing = &*PRICING;
        let reset = "2026-12-08T06:00:00Z";
        let at = |hours| time("2026-12-03T12:00:00Z") + Duration::hours(hours);
        let shared = cli_weekly_quota(reset, false);
        let separate = cli_weekly_quota(reset, true);
        let mut missing = statusline_report("1970-01-01T00:00:00Z", reset);
        // Vary only membership evidence here, not the quota generation.
        missing
            .windows
            .iter_mut()
            .find(|quota| quota.id == WEEKLY_STORAGE_KEY)
            .unwrap()
            .used_percent = 25.0;
        let observe = |hours, report: &QuotaReport| {
            update_usage(
                &storage,
                native(vec![
                    event(at(0), "gemini-4-neon", 20),
                    event(at(0), ARGON_MODEL, 70),
                    event(at(1), ARGON_MODEL, 11),
                    event(at(2), ARGON_MODEL, 13),
                    event(at(3), ARGON_MODEL, 17),
                    event(at(3) + Duration::minutes(30), ARGON_MODEL, 19),
                    event(at(4), ARGON_MODEL, 29),
                ]),
                at(hours),
                pricing,
                &report.windows,
                report.shared_argon,
            )
            .unwrap()
            .weekly_cycle
            .unwrap()
            .tokens
        };

        assert_eq!(observe(0, &shared), 90);
        assert_eq!(observe(1, &missing), 90);
        assert_eq!(observe(2, &shared), 114);
        assert_eq!(observe(3, &separate), 114);
        assert_eq!(observe(4, &shared), 143);
    }

    #[test]
    fn argon_evidence_stays_in_its_week_when_early_resets_move_the_boundary() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let pricing = &*PRICING;
        let split = time("2026-12-05T06:00:00Z");
        let original = cli_weekly_quota("2026-12-08T06:00:00Z", false);
        let successor = statusline_report("1970-01-01T00:00:00Z", "2026-12-12T06:00:00Z");
        let mut jittered = cli_weekly_quota("2026-12-12T06:02:30Z", false);
        // Confirm membership with timer jitter, not a second reset (41% -> 25%).
        jittered
            .windows
            .iter_mut()
            .find(|q| q.id == WEEKLY_STORAGE_KEY)
            .unwrap()
            .used_percent = 42.0;
        let observe = |now, report: &QuotaReport| {
            update_usage(
                &storage,
                native(vec![
                    event(split - Duration::seconds(1), "gemini-4-neon", 20),
                    event(split - Duration::seconds(1), ARGON_MODEL, 70),
                    event(split, "gemini-4-neon", 11),
                    event(split, ARGON_MODEL, 13),
                ]),
                now,
                pricing,
                &report.windows,
                report.shared_argon,
            )
            .unwrap()
        };

        assert_eq!(observe(split, &original).weekly_cycle.unwrap().tokens, 114);
        let shifted = observe(split + Duration::minutes(1), &successor);
        assert_eq!(shifted.weekly_cycles[0].usage.tokens, 11);
        assert_eq!(shifted.weekly_cycles[1].ended_at, Some(split));
        assert_neon_argon_week(&shifted.weekly_cycles[1], (20, 1), (70, 1));
        assert_limit(&shifted.weekly_cycles[1].usage, 25.0);
        let confirmed = observe(split + Duration::minutes(3), &jittered);
        assert_eq!(confirmed.weekly_cycles[0].started_at, split);
        assert_neon_argon_week(&confirmed.weekly_cycles[0], (11, 1), (13, 1));
        assert_eq!(confirmed.weekly_cycles[1], shifted.weekly_cycles[1]);
    }

    #[test]
    fn legacy_open_argon_subtotal_proves_only_the_original_covered_time() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let pricing = &*PRICING;
        let observed_at = time("2026-12-03T12:00:00Z");
        let reset = time("2026-12-08T06:00:00Z");
        let mut week = Week::new(Window {
            start: reset - Duration::days(7),
            reset,
        });
        week.observe_argon(Some(true), observed_at);
        let events = || {
            vec![
                event(observed_at, "gemini-4-neon", 20),
                event(observed_at, ARGON_MODEL, 70),
                event(observed_at + Duration::minutes(1), ARGON_MODEL, 97),
            ]
        };
        let cycle = aggregate(
            native(events()),
            observed_at,
            pricing,
            None,
            true,
            &mut [week],
            false,
        )
        .weekly_cycles
        .pop()
        .unwrap();
        storage
            .save_reset_cycles(
                "antigravity",
                "",
                WEEKLY_STORAGE_KEY,
                &[StoredResetCycle {
                    cycle,
                    recovery: CycleRecovery {
                        baseline_tokens: 90,
                        merged_balances: Vec::new(),
                        covered_until: observed_at,
                        cutoff_is_quota_observation: false,
                        uncertain_until: None,
                        boundary_conflict: false,
                        baseline_excludes_omp_image_usage: false,
                    },
                    exhausted_at: None,
                }],
            )
            .unwrap();

        let closed = update_usage(
            &storage,
            native(events()),
            reset,
            pricing,
            &[],
            ArgonPools::default(),
        )
        .unwrap();
        assert_eq!(closed.last_30_days.unwrap().tokens, 187);
        assert_neon_argon_week(&closed.weekly_cycles[0], (20, 1), (70, 1));
        assert_eq!(closed.weekly_cycles[0].usage.quota_used_percent, None);
        assert_eq!(closed.weekly_cycles[0].usage.estimated_limit_usd, None);
    }

    #[test]
    fn absent_expired_wrong_pool_and_model_only_resets_do_not_define_a_window() {
        let now = time("2026-12-03T12:00:00Z");
        let quota = QuotaWindow {
            id: "geminiWeekly".into(),
            label: "Weekly".into(),
            used_percent: 0.0,
            resets_at: None,
            period_seconds: 604800,
            format: QuotaFormat::Percent,
            used_value: None,
            limit_value: None,
            unit: None,
            estimated: false,
            source_note: None,
        };
        assert!(Window::observed(std::slice::from_ref(&quota), "geminiWeekly", now).is_none());
        let expired = QuotaWindow {
            resets_at: Some(now),
            ..quota.clone()
        };
        assert!(Window::observed(&[expired], "geminiWeekly", now).is_none());
        let fallback = QuotaWindow {
            resets_at: Some(now + Duration::hours(1)),
            estimated: true,
            ..quota.clone()
        };
        assert!(Window::observed(&[fallback], "geminiWeekly", now).is_none());
        let wrong_pool = QuotaWindow {
            id: "claudeWeekly".into(),
            resets_at: Some(now + Duration::hours(1)),
            ..quota
        };
        assert!(Window::observed(&[wrong_pool], "geminiWeekly", now).is_none());
    }

    #[test]
    fn overlapping_legacy_week_observations_keep_history_without_double_counting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.db");
        let storage = Storage::open(&path).unwrap();
        let legacy = [
            json!({"start":"2026-11-27T16:40:24Z","reset":"2026-12-04T16:40:24Z"}),
            json!({"start":"2026-12-01T06:17:29Z","reset":"2026-12-08T06:17:29Z"}),
            json!({"start":"2026-12-01T06:20:05Z","reset":"2026-12-08T06:20:05Z"}),
        ];
        storage
            .record_usage_events(LEGACY_WINDOW_LEDGER, "", 1, &legacy, |window| {
                log_usage::usage_event_key(&window["reset"])
            })
            .unwrap();
        let split = time("2026-12-01T06:17:29Z");
        let observations = || {
            vec![
                event(split - Duration::seconds(1), "gemini-3.1-pro", 31),
                event(split, "gemini-3.1-pro", 4),
                event(time("2026-12-04T12:44:00Z"), "gemini-3.1-pro", 7),
            ]
        };
        let pricing = &*PRICING;
        let quotas = statusline_quota("2026-12-04T15:18:55Z", "2026-12-08T06:20:05Z");
        let usage = update_usage(
            &storage,
            native(observations()),
            time("2026-12-04T12:44:54Z"),
            pricing,
            &quotas,
            ArgonPools::default(),
        )
        .unwrap();
        assert_eq!(usage.session_cycle.unwrap().tokens, 7);
        assert_eq!(usage.weekly_cycles.len(), 2);
        let current = &usage.weekly_cycles[0];
        let prior = &usage.weekly_cycles[1];
        assert_eq!((current.started_at, current.ended_at), (split, None));
        assert_eq!(current.scheduled_reset_at, time("2026-12-08T06:20:05Z"));
        assert_eq!(current.usage.tokens, 11);
        assert_eq!(current.usage.quota_used_percent, Some(41.0));
        assert_eq!(prior.started_at, time("2026-11-27T16:40:24Z"));
        assert_eq!(prior.ended_at, Some(split));
        assert_eq!(prior.scheduled_reset_at, time("2026-12-04T16:40:24Z"));
        assert_eq!(prior.usage.tokens, 31);
        assert_eq!(prior.usage.quota_used_percent, None);

        drop(storage);
        let reopened = Storage::open(&path).unwrap();
        let rows = reopened
            .load_reset_cycles("antigravity", "", WEEKLY_STORAGE_KEY)
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_limit(&rows[0].cycle.usage, 41.0);
        assert_eq!(rows[1].cycle.usage.quota_used_percent, None);
        let mut replay = observations();
        replay.push(event(split, "gemini-3.1-pro", 5));
        for events in [replay, Vec::new()] {
            let missing = update_usage(
                &reopened,
                native(events),
                time("2026-12-04T13:00:00Z"),
                pricing,
                &[],
                ArgonPools::default(),
            )
            .unwrap();
            assert!(missing.session_cycle.is_none() && missing.weekly_cycle.is_none());
            assert_eq!(
                missing.weekly_cycles.as_slice(),
                std::slice::from_ref(prior)
            );
        }
        let expired = update_usage(
            &reopened,
            native(Vec::new()),
            current.scheduled_reset_at,
            pricing,
            &quotas,
            ArgonPools::default(),
        )
        .unwrap();
        assert_eq!(
            expired.observed_reset_windows,
            Some(ObservedResetWindows {
                session: false,
                weekly: false,
            })
        );
        assert!(expired.session_cycle.is_none() && expired.weekly_cycle.is_none());
        assert_eq!(expired.weekly_cycles.len(), 2);
        assert_eq!(
            expired.weekly_cycles[0].ended_at,
            Some(current.scheduled_reset_at)
        );
        assert_eq!(expired.weekly_cycles[0].usage.tokens, 16);
        assert_limit(&expired.weekly_cycles[0].usage, 41.0);
        assert_eq!(&expired.weekly_cycles[1], prior);
        let rows = reopened
            .load_reset_cycles("antigravity", "", WEEKLY_STORAGE_KEY)
            .unwrap();
        assert!(rows.iter().all(|row| row.cycle.ended_at.is_some()));

        let resumed = update_usage(
            &reopened,
            native(vec![event(
                current.scheduled_reset_at,
                "gemini-3.1-pro",
                19,
            )]),
            current.scheduled_reset_at,
            pricing,
            &statusline_quota("1970-01-01T00:00:00Z", "2026-12-15T06:20:05Z"),
            ArgonPools::default(),
        )
        .unwrap();
        assert_eq!(resumed.weekly_cycle.unwrap().tokens, 19);
        assert_eq!(
            resumed.weekly_cycles[0].started_at,
            current.scheduled_reset_at
        );
        assert_eq!(
            &resumed.weekly_cycles[1..],
            expired.weekly_cycles.as_slice()
        );
    }

    #[test]
    fn new_live_reports_replace_early_windows_but_do_not_reopen_superseded_ones() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let pricing = &*PRICING;
        let opening = time("2026-12-01T06:00:00Z");
        let split = time("2026-12-05T06:00:00Z");
        let session_reset = time("2026-12-05T06:03:00Z");
        let observe = |now: &str, session: &str, week: &str| {
            update_usage(
                &storage,
                native(vec![
                    event(opening, "gemini-3.1-pro", 8),
                    event(split - Duration::seconds(1), "gemini-3.1-pro", 3),
                    event(split, "gemini-3.1-pro", 5),
                    event(session_reset, "gemini-3.1-pro", 6),
                ]),
                time(now),
                pricing,
                &statusline_quota(session, week),
                ArgonPools::default(),
            )
            .unwrap()
        };

        let original = observe(
            "2026-12-05T06:00:01Z",
            "2026-12-05T06:03:00Z",
            "2026-12-08T06:00:00Z",
        );
        assert_eq!(original.weekly_cycle.unwrap().tokens, 16);
        assert_eq!(original.session_cycle.unwrap().tokens, 8);

        let switched = observe(
            "2026-12-05T06:03:00Z",
            "2026-12-05T06:03:00Z",
            "2026-12-12T06:00:00Z",
        );
        assert!(switched.session_cycle.is_none());
        assert_eq!(switched.weekly_cycle.unwrap().tokens, 11);
        assert_eq!(switched.weekly_cycles[1].ended_at, Some(split));
        assert_eq!(switched.weekly_cycles[1].usage.tokens, 11);
        assert_eq!(switched.weekly_cycles[1].usage.quota_used_percent, None);
        assert_eq!(switched.weekly_cycles[1].usage.estimated_limit_usd, None);
        assert_eq!(switched.weekly_cycles[1].usage.reference_limit_usd, None);

        let jittered = observe(
            "2026-12-05T06:04:00Z",
            "2026-12-05T11:03:00Z",
            "2026-12-12T06:02:30Z",
        );
        assert_eq!(jittered.weekly_cycles.len(), 2);
        assert_eq!(jittered.weekly_cycles[0].started_at, split);
        assert_eq!(
            jittered.weekly_cycles[0].scheduled_reset_at,
            time("2026-12-12T06:02:30Z")
        );
        assert_eq!(jittered.session_cycle.unwrap().tokens, 6);
        assert_eq!(jittered.weekly_cycle.unwrap().tokens, 11);
        assert_eq!(jittered.weekly_cycles[1], switched.weekly_cycles[1]);

        let previous = observe(
            "2026-12-05T06:05:00Z",
            "2026-12-05T11:03:00Z",
            "2026-12-08T06:00:00Z",
        );
        assert!(previous.weekly_cycle.is_none());
        assert_eq!(
            previous.weekly_cycles,
            vec![switched.weekly_cycles[1].clone()]
        );
    }

    #[test]
    fn model_labels_are_bounded_identifiers_not_free_text_or_paths() {
        for name in [
            "gemini-4-hydrogen-tiered-xhigh",
            "Gemini 3.1 Pro (High)",
            "claude-opus-4-6-thinking",
            "Claude Sonnet 4.6 (Thinking)",
            "GPT-OSS-120B",
        ] {
            assert!(safe_model_name(name), "{name}");
        }
        for name in [
            "gemini-4-private-project",
            "gemini-4-argon/secret",
            "gpt-5 https://example.invalid",
            "me@example.invalid",
            "C:/workspace",
            "gemini-3.1-pro\n",
            "auto",
            "private",
        ] {
            assert!(!safe_model_name(name), "{name}");
        }
    }

    #[test]
    fn catalog_aliases_cannot_escape_cross_source_deduplication() {
        let now = time("2026-12-03T12:00:00Z");
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let quota = statusline_quota("2026-12-03T13:00:00Z", "2026-12-08T06:00:00Z");
        for (name, alias, canonical) in [
            (
                "gemini-3-flash",
                "gemini-3-flash-preview",
                "gemini-3-flash-preview",
            ),
            (
                "Gemini 3 Flash (High)",
                "gemini-3-flash-preview",
                "gemini-3-flash-preview",
            ),
            (
                "gemini-3.5-flash-preview",
                "gemini-3.5-flash",
                "gemini-3.5-flash",
            ),
        ] {
            let history = update_usage(
                &storage,
                Observations {
                    native: vec![event(now, name, 50)],
                    pi: pi_rows(vec![LocalEvent {
                        source: "pi",
                        ..event(now, alias, 50)
                    }]),
                    ..Default::default()
                },
                now,
                &PRICING,
                &quota,
                ArgonPools::default(),
            )
            .unwrap();
            for period in [history.today, history.session_cycle, history.weekly_cycle] {
                let period = period.unwrap();
                assert_eq!(period.tokens, 50, "{name}");
                assert!(period.estimated_cost_usd.is_some());
                assert!(!period.estimate_complete);
                assert!(period.estimated_limit_usd.is_none());
            }
            let rows = history.weekly_cycles[0].model_usage.as_ref().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].request_count, Some(1));
            assert_eq!(rows[0].model, canonical);
        }
    }

    #[test]
    fn overlaps_across_midnight_are_partial_without_discarding_distinct_requests() {
        use chrono::TimeZone;
        let midnight = Local
            .with_ymd_and_hms(2026, 12, 4, 0, 0, 0)
            .single()
            .unwrap()
            .to_utc();
        let before = midnight - Duration::seconds(1);
        let now = midnight + Duration::seconds(1);
        let reset = (now + Duration::hours(1)).to_rfc3339();
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let pi = |count| LocalEvent {
            source: "pi",
            ..event(now, "Gemini 4 Neon (High)", count)
        };
        let mut different_split = pi(80);
        different_split.tokens.input = 60;
        different_split.tokens.output = 20;
        different_split.cache_usage = Some((0, 60));
        let observe = |pi| {
            update_usage(
                &storage,
                Observations {
                    native: vec![event(before, "gemini-4-neon", 80)],
                    pi: pi_rows(pi),
                    ..Default::default()
                },
                now,
                &PRICING,
                &statusline_quota(&reset, &reset),
                ArgonPools::default(),
            )
            .unwrap()
        };
        let distinct = observe(vec![pi(50), different_split]);
        assert_limit(&distinct.weekly_cycle.unwrap(), 41.0);
        assert_eq!(distinct.last_30_days.unwrap().tokens, 210);
        let overlap = observe(vec![pi(80), pi(50)]);
        let today = overlap.today.unwrap();
        let yesterday = overlap.yesterday.unwrap();
        assert_eq!((today.tokens, yesterday.tokens), (50, 80));
        assert!(!today.estimate_complete && !yesterday.estimate_complete);
        for period in [
            overlap.last_30_days,
            overlap.session_cycle,
            overlap.weekly_cycle,
        ] {
            let period = period.unwrap();
            assert_eq!(period.tokens, 130);
            assert!(!period.estimate_complete);
            assert_eq!(period.estimated_limit_usd, None);
            assert!((period.estimated_cost_usd.unwrap() - 0.00039).abs() < 1e-12);
        }
        let model = &overlap.weekly_cycles[0].model_usage.as_ref().unwrap()[0];
        assert_eq!(model.request_count, Some(2));
        assert!(!model.cost_complete);
    }

    #[test]
    fn partial_sources_and_inconsistent_zero_totals_only_allow_reference_limits() {
        let now = time("2026-12-03T12:00:00Z");
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let quota = statusline_quota("2026-12-03T13:00:00Z", "2026-12-08T06:00:00Z");
        for incomplete in [false, true] {
            let pi = if incomplete {
                Vec::new()
            } else {
                vec![LocalEvent {
                    total: 0,
                    pricing_complete: false,
                    source: "pi",
                    ..event(now, "gemini-4-neon", 90)
                }]
            };
            let history = update_usage(
                &storage,
                Observations {
                    native: vec![event(now, "gemini-4-neon", 80)],
                    pi: pi_rows(pi),
                    incomplete,
                    ..Default::default()
                },
                now,
                &PRICING,
                &quota,
                ArgonPools::default(),
            )
            .unwrap();
            assert_reference(history.session_cycle.as_ref().unwrap(), 14.0);
            assert_reference(history.weekly_cycle.as_ref().unwrap(), 41.0);
            for period in [history.today, history.session_cycle, history.weekly_cycle] {
                let period = period.unwrap();
                assert_eq!(period.tokens, 80);
                assert!(!period.estimate_complete);
                assert!(period.estimated_limit_usd.is_none());
            }
        }
    }
}
