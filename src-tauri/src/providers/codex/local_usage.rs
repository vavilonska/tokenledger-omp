use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Days, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use walkdir::WalkDir;

use crate::{
    models::{CycleModelUsage, QuotaWindow, ResetCycleUsage, UsageHistory, UsagePeriod},
    pricing::{ModelPricing, ModelRates, RequestSpeed, TokenBreakdown},
    storage::{CycleRecovery, Storage, StoredResetCycle},
};

use super::{observations, CodexError};
use crate::providers::{
    daily_usage::DailyUsageAccumulator,
    log_usage::{parse_log_timestamp, usage_event_key, LogCacheError},
    omp_usage, pi_usage,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenEvent {
    pub timestamp: DateTime<Utc>,
    pub model: String,
    pub input: u64,
    pub cached: u64,
    pub output: u64,
    pub reasoning: u64,
    pub total: u64,
    // Only source evidence can distinguish a fallback total from an explicit conflict.
    #[serde(default)]
    total_is_fallback: bool,
    #[serde(default)]
    pub cache_write_30m: u64,
    #[serde(default)]
    pub cache_write_12h: u64,
    #[serde(default = "usage_is_complete")]
    pub usage_complete: bool,
    #[serde(default = "usage_is_complete")]
    pub speed_known: bool,
    #[serde(default)]
    pub cache_usage: Option<(u64, u64)>,
    #[serde(
        default,
        alias = "is_fast",
        deserialize_with = "deserialize_codex_speed"
    )]
    pub speed: RequestSpeed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
}

fn usage_is_complete() -> bool {
    true
}

// Codex's legacy boolean was derived directly from its persisted request tier.
fn deserialize_codex_speed<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<RequestSpeed, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredSpeed {
        Current(RequestSpeed),
        Legacy(bool),
    }
    Ok(match StoredSpeed::deserialize(deserializer)? {
        StoredSpeed::Current(speed) => speed,
        StoredSpeed::Legacy(true) => RequestSpeed::Fast,
        StoredSpeed::Legacy(false) => RequestSpeed::Standard,
    })
}

const OMP_USAGE_SOURCE: &str = "Oh My Pi";
// v12 checkpoints independent quota/activity evidence after journaling usage.
const LOG_CACHE_SCHEMA_VERSION: u8 = 12;
const OLDEST_RECOVERABLE_LOG_SCHEMA: u8 = 4;

#[cfg(test)]
#[path = "cache_write_regressions.rs"]
mod cache_write_regressions;

struct CycleBucket {
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    scheduled_reset_at: DateTime<Utc>,
    used_percent: Option<f64>,
    exhausted_at: Option<DateTime<Utc>>,
    subscription: Option<SubscriptionSubtotal>,
    observed_tokens: u64,
    recovered_tokens: u64,
    recovered_balances: Vec<u64>,
    recovery: Option<CycleRecovery>,
    accumulator: DailyUsageAccumulator,
    model_usage: HashMap<String, CycleModelUsage>,
}

struct SubscriptionSubtotal {
    cutoff_ms: i64,
    credits: bool,
    interval_start_ms: Option<i64>,
    interval_cost: Option<f64>,
}

#[path = "weekly.rs"]
mod weekly;

pub fn scan_local_usage(
    storage: &Storage,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    quotas: &[QuotaWindow],
    expected_account_id: Option<&str>,
    account_identity: Option<&str>,
    live: &[observations::Point],
) -> Result<UsageHistory, CodexError> {
    let home = home_directory();
    let configured_home = crate::provider_environment::value("CODEX_HOME");
    let homes = codex_homes(configured_home.as_deref().map(OsStr::new), &home);
    // Verify the OMP account and retain its facts only once for both price bases.
    let cursor = account_identity
        .map(|id| storage.omp_observation_cursor(id))
        .transpose()?
        .flatten();
    let id = account_identity.unwrap_or_default();
    let rates = pricing
        .archive_key
        .get_or_init(|| crate::storage::codex_archive::rate_key(pricing));
    let cut = storage.archive_cutoff(id, rates, now)?;
    let retain_pi = |from| {
        pi_usage::retain_codex(storage, account_identity, from).unwrap_or_else(|_| {
            crate::app_warn!(
                "plugin:pi",
                "pi usage history could not be folded into Codex"
            );
            pi_usage::CodexPi::default()
        })
    };
    let mut pi = retain_pi(cut);
    let pi_from = match cut {
        Some(at) if storage.archive_valid(id, at)? => Some(at),
        _ => None,
    };
    let load = |cut| {
        scan_codex_with_evidence(
            storage,
            &homes,
            account_identity,
            expected_account_id,
            cut,
            now,
        )
    };
    let (mut events, mut native, native_from) = load(pi_from)?;
    if pi_from.is_some() && native_from.is_none() {
        storage.reopen_archive(id)?;
    }
    let replay = crate::storage::codex_archive::Replay {
        id,
        pricing: rates,
        native: &native.points,
    };
    let mut omp = omp_usage::retain(storage, now, expected_account_id, cursor, &replay)
        .unwrap_or_else(|_| {
            crate::app_warn!(
                "plugin:omp",
                "Oh My Pi usage history could not be folded into Codex"
            );
            omp_usage::OmpUsage::default()
        });
    if omp.owner.is_none() {
        // No OMP rows were admitted. Keep the independently verified native
        // horizon, without treating this as evidence of OMP silence.
        omp.replay_from = match native_from {
            Some(at) if storage.archive_valid(id, at)? => Some(at),
            _ => None,
        };
    }
    // A newly recovered OMP file can invalidate a native suffix after it
    // was read. Never mix two different replay horizons in one projection.
    if native_from.is_some() && omp.replay_from.is_none() {
        (events, native, _) = load(None)?;
    }
    if pi_from.is_some() && omp.replay_from.is_none() {
        pi = retain_pi(None);
    }
    let replay = crate::storage::codex_archive::Replay {
        id,
        pricing: rates,
        native: &native.points,
    };
    let mut credit_pricing = ModelPricing::new(
        crate::pricing::PricingSupplement::decode(include_bytes!(
            "../../../resources/pricing_supplement.json"
        ))
        .expect("valid bundled credit aliases"),
        crate::pricing::PricingCatalog::default(),
        crate::pricing::PricingCatalog::default(),
    );
    credit_pricing.codex_credit_mode = true;
    storage
        .codex_refresh(|db| {
            let timeline = observations::observe_from(
                db,
                id,
                observations::Scan {
                    now: now.timestamp_millis(),
                    live,
                    codex: &native,
                    omp: &omp.evidence,
                    pi: &pi.evidence,
                },
                omp.replay_from,
            )?;
            let inputs = Inputs {
                now,
                quotas,
                events: &events,
                omp: &omp,
                pi: &pi,
                timeline: &timeline,
            };
            let history = weekly::build(db, id, &inputs, pricing, &credit_pricing)?;
            crate::storage::codex_archive::checkpoint(
                db,
                &replay,
                omp.owner.as_deref(),
                now,
                &history.weekly_cycles,
            )?;
            Ok(history)
        })
        .map_err(Into::into)
}

struct Inputs<'a> {
    now: DateTime<Utc>,
    quotas: &'a [QuotaWindow],
    events: &'a [TokenEvent],
    omp: &'a omp_usage::OmpUsage,
    pi: &'a pi_usage::CodexPi,
    timeline: &'a observations::Timeline,
}

fn scan_usage_basis(
    inputs: &Inputs<'_>,
    pricing: &ModelPricing,
    persisted_cycles: &[StoredResetCycle],
) -> (UsageHistory, Vec<StoredResetCycle>) {
    let Inputs {
        now,
        quotas,
        events,
        omp,
        pi,
        timeline,
    } = *inputs;

    let session_start = super::cycle_start(quotas, "session", now);
    let weekly_start = current_weekly_anchor(quotas, now).and_then(|a| {
        let live_reset = a.scheduled_reset_at.timestamp_millis();
        timeline
            .current_reset
            .filter(|&canonical| {
                canonical.abs_diff(live_reset) <= observations::RESET_JITTER_MS as u64
            })
            .and_then(|canonical| DateTime::from_timestamp_millis(canonical - 604_800_000))
    });
    let mut accumulator = DailyUsageAccumulator::default();
    let mut session_accumulator = DailyUsageAccumulator::default();
    let mut weekly_accumulator = DailyUsageAccumulator::default();
    let anchors = timeline
        .anchors
        .iter()
        .filter(|a| omp.replay_from.is_none_or(|from| a.started_at >= from))
        .cloned()
        .collect();
    let mut cycle_buckets = restore_cycle_buckets(anchors, persisted_cycles, now);
    for bucket in &mut cycle_buckets {
        let reset = bucket.scheduled_reset_at.timestamp_millis();
        if let Some(state) = timeline.estimates.get(&reset) {
            bucket.subscription = Some(SubscriptionSubtotal {
                cutoff_ms: bucket
                    .exhausted_at
                    .map_or(state.cutoff, |t| t.timestamp_millis().min(state.cutoff)),
                credits: pricing.codex_credit_mode,
                interval_start_ms: state.interval_start.map(|p| p.at_ms),
                interval_cost: Some(0.0),
            });
        }
    }
    aggregate_into(
        events,
        now,
        pricing,
        &mut accumulator,
        session_start,
        &mut session_accumulator,
        weekly_start,
        &mut weekly_accumulator,
        &mut cycle_buckets,
    );
    let includes_omp = omp.aggregate_into(
        now,
        pricing,
        session_start,
        weekly_start,
        &mut accumulator,
        &mut session_accumulator,
        &mut weekly_accumulator,
        |timestamp, model, tokens, cost, unknown_model, cache_usage| {
            add_cycle_event(
                &mut cycle_buckets,
                timestamp,
                model,
                tokens,
                cost,
                OMP_USAGE_SOURCE,
                unknown_model,
                cache_usage,
            );
        },
    );
    let includes_pi = pi.aggregate_into(now, pricing, &mut accumulator);
    let mut sources = vec!["Codex"];
    if includes_omp {
        sources.push(OMP_USAGE_SOURCE);
    }
    if includes_pi {
        sources.push("pi");
    }
    let source_note = if pricing.codex_credit_mode {
        format!(
            "{} logs · Subscription usage equivalent",
            sources.join(" + ")
        )
    } else {
        format!("{} logs · API list price estimate", sources.join(" + "))
    };
    let source_note = source_note.as_str();
    let mut usage = accumulator.build(now, source_note);
    usage.session_cycle = cycle_period(
        session_accumulator,
        now,
        source_note,
        quota_used_percent(quotas, "session"),
    );
    let mut fresh_cycles = build_history(cycle_buckets, now, source_note, Some(timeline));
    usage.weekly_cycle = current_weekly_period(
        &mut fresh_cycles,
        weekly_start,
        now,
        quota_used_percent(quotas, "weekly"),
    )
    .or_else(|| {
        weekly_fallback_period(
            weekly_accumulator,
            &fresh_cycles,
            weekly_start,
            now,
            source_note,
            quota_used_percent(quotas, "weekly"),
        )
    });
    (usage, fresh_cycles)
}

fn current_weekly_anchor(
    quotas: &[QuotaWindow],
    now: DateTime<Utc>,
) -> Option<omp_usage::QuotaCycleAnchor> {
    let quota = quotas
        .iter()
        .find(|quota| quota.id == "weekly" && quota.period_seconds == 604800)?;
    let scheduled_reset_at = quota.resets_at.filter(|reset| *reset > now)?;
    let period_seconds = i64::try_from(quota.period_seconds).ok()?;
    let started_at =
        scheduled_reset_at.checked_sub_signed(chrono::Duration::seconds(period_seconds))?;
    Some(omp_usage::QuotaCycleAnchor {
        started_at,
        scheduled_reset_at,
        used_percent: quota.used_percent.clamp(0.0, 100.0),
        exhausted_at: (quota.used_percent >= 100.0).then_some(now),
    })
}

fn build_cycle_buckets(
    mut anchors: Vec<omp_usage::QuotaCycleAnchor>,
    now: DateTime<Utc>,
) -> Vec<CycleBucket> {
    anchors.retain(|anchor| anchor.started_at <= now);
    anchors.sort_by_key(|anchor| anchor.started_at);
    let mut merged: Vec<omp_usage::QuotaCycleAnchor> = Vec::new();
    for anchor in anchors {
        if let Some(previous) = merged.last_mut() {
            if anchor.started_at == previous.started_at
                && anchor.scheduled_reset_at == previous.scheduled_reset_at
            {
                previous.used_percent = anchor.used_percent;
                previous.exhausted_at = previous
                    .exhausted_at
                    .into_iter()
                    .chain(anchor.exhausted_at)
                    .min();
                continue;
            }
        }
        merged.push(anchor);
    }
    (0..merged.len())
        .map(|index| CycleBucket {
            started_at: merged[index].started_at,
            ended_at: merged.get(index + 1).map(|anchor| anchor.started_at),
            scheduled_reset_at: merged[index].scheduled_reset_at,
            used_percent: Some(merged[index].used_percent),
            exhausted_at: merged[index].exhausted_at,
            subscription: None,
            observed_tokens: 0,
            recovered_tokens: 0,
            recovered_balances: Vec::new(),
            recovery: None,
            accumulator: DailyUsageAccumulator::default(),
            model_usage: HashMap::new(),
        })
        .collect()
}

fn corrected_recovery(record: &StoredResetCycle) -> CycleRecovery {
    let mut recovery = record.recovery.clone();
    if recovery.baseline_excludes_omp_image_usage {
        return recovery;
    }
    // A fact's timestamp alone cannot show that an old baseline included it.
    // Use only the dedicated model's explicitly attributed OMP subtotal in the
    // stored cycle, including when the display grouped it under Other.
    let image_tokens = record
        .cycle
        .usage
        .model_breakdown
        .iter()
        .flat_map(|breakdown| &breakdown.models)
        .flat_map(|model| {
            model.variants.iter().flatten().filter(move |variant| {
                let (model_name, source) = if model.model == "Other" {
                    let Some(parts) = variant.model.split_once(" · ") else {
                        return false;
                    };
                    parts
                } else {
                    (model.model.as_str(), variant.model.as_str())
                };
                model_name == omp_usage::OMP_CODEX_IMAGE_MODEL && source == OMP_USAGE_SOURCE
            })
        })
        .fold(0_u64, |sum, variant| {
            sum.saturating_add(variant.total_tokens)
        });
    // The stored subtotal may include calls newer than the immutable coverage.
    // At most the excess over the baseline can belong to that newer usage.
    let outside_baseline = record
        .cycle
        .usage
        .tokens
        .saturating_sub(recovery.baseline_tokens);
    recovery.baseline_tokens = recovery
        .baseline_tokens
        .saturating_sub(image_tokens.saturating_sub(outside_baseline));
    recovery.baseline_excludes_omp_image_usage = true;
    recovery
}

fn restore_cycle_buckets(
    mut anchors: Vec<omp_usage::QuotaCycleAnchor>,
    persisted: &[StoredResetCycle],
    now: DateTime<Utc>,
) -> Vec<CycleBucket> {
    let mut buckets: Vec<_> = persisted
        .iter()
        .map(|record| {
            let cycle = &record.cycle;
            CycleBucket {
                started_at: cycle.started_at,
                ended_at: cycle.ended_at,
                scheduled_reset_at: cycle.scheduled_reset_at,
                used_percent: cycle.usage.quota_used_percent,
                exhausted_at: record.exhausted_at,
                subscription: None,
                observed_tokens: 0,
                recovered_tokens: 0,
                recovered_balances: vec![0; record.recovery.merged_balances.len()],
                recovery: Some(corrected_recovery(record)),
                accumulator: DailyUsageAccumulator::default(),
                model_usage: HashMap::new(),
            }
        })
        .collect();
    // Reject conflicts before clustering: an interior anchor close to a stored
    // end must not swallow a valid anchor exactly at that end.
    anchors.retain(|candidate| {
        if candidate.started_at > now {
            return false;
        }
        if let Some(bucket) = buckets.iter_mut().find(|bucket| {
            bucket
                .started_at
                .timestamp_millis()
                .abs_diff(candidate.started_at.timestamp_millis())
                <= observations::RESET_JITTER_MS as u64
                && bucket
                    .scheduled_reset_at
                    .timestamp_millis()
                    .abs_diff(candidate.scheduled_reset_at.timestamp_millis())
                    <= observations::RESET_JITTER_MS as u64
        }) {
            bucket.used_percent = Some(candidate.used_percent);
            bucket.exhausted_at = bucket
                .exhausted_at
                .into_iter()
                .chain(candidate.exhausted_at)
                .min();
            return false;
        }
        // Closed boundaries are authoritative. An open snapshot cannot be split
        // inside its attested coverage without inventing a token attribution.
        if let Some(bucket) = buckets.iter_mut().find(|bucket| {
            candidate.started_at > bucket.started_at
                && match bucket.ended_at {
                    Some(end) => candidate.started_at < end,
                    None => bucket
                        .recovery
                        .as_ref()
                        .is_some_and(|recovery| candidate.started_at <= recovery.covered_until),
                }
        }) {
            if bucket.ended_at.is_none() {
                if let Some(recovery) = &mut bucket.recovery {
                    recovery.boundary_conflict = true;
                }
            }
            return false;
        }
        true
    });
    for mut candidate in build_cycle_buckets(anchors, now) {
        // Recompute adjacency only after rejecting conflicting candidates.
        candidate.ended_at = None;
        buckets.push(candidate);
    }
    buckets.sort_by_key(|bucket| bucket.started_at);
    for index in 0..buckets.len().saturating_sub(1) {
        if buckets[index].ended_at.is_none() {
            buckets[index].ended_at = Some(buckets[index + 1].started_at);
        }
    }
    buckets
}

#[cfg(test)]
fn add_omp_cycle_events(
    buckets: &mut [CycleBucket],
    events: &[omp_usage::PricedOmpEvent],
    pricing: &ModelPricing,
) {
    for event in events {
        add_cycle_event(
            buckets,
            event.timestamp,
            &event.model,
            event.total,
            event.cost,
            OMP_USAGE_SOURCE,
            event.cost.is_none() && !model_has_rates(&event.timestamp, &event.model, pricing),
            event.cache_usage,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn add_cycle_event(
    buckets: &mut [CycleBucket],
    timestamp: DateTime<Utc>,
    model: &str,
    tokens: u64,
    cost: Option<f64>,
    source: &str,
    unknown_model: bool,
    cache_usage: Option<(u64, u64)>,
) {
    let Some(bucket) = buckets.iter_mut().rev().find(|bucket| {
        timestamp >= bucket.started_at
            && bucket.ended_at.is_none_or(|ended_at| timestamp < ended_at)
    }) else {
        return;
    };
    // Extra-credit requests retain their facts, but contribute no subscription cost.
    // Equal timestamps remain within the observed subscription allowance.
    let extra = bucket.exhausted_at.is_some_and(|cutoff| timestamp > cutoff);
    let past_observation = bucket.subscription.as_mut().is_some_and(|subtotal| {
        let at = timestamp.timestamp_millis();
        let past = at > subtotal.cutoff_ms;
        if subtotal.credits
            && !past
            && !extra
            && subtotal.interval_start_ms.is_some_and(|start| at > start)
        {
            subtotal.interval_cost = subtotal.interval_cost.zip(cost).map(|(sum, c)| sum + c);
        }
        past
    });
    let cost = if extra || past_observation {
        Some(0.0)
    } else {
        cost
    };
    let model = model.trim();
    let model = if model.is_empty() {
        "Unattributed"
    } else {
        model
    };
    let entry = bucket
        .model_usage
        .entry(model.to_lowercase())
        .or_insert_with(|| CycleModelUsage {
            model: model.to_owned(),
            total_tokens: 0,
            request_count: Some(0),
            cost_usd: None,
            cost_complete: true,
        });
    entry.total_tokens = entry.total_tokens.saturating_add(tokens);
    entry.request_count = entry.request_count.map(|count| count.saturating_add(1));
    if let Some(cost) = cost {
        entry.cost_usd = Some(entry.cost_usd.unwrap_or_default() + cost);
    } else {
        entry.cost_complete = false;
    }
    bucket.observed_tokens = bucket.observed_tokens.saturating_add(tokens);
    if let Some(recovery) = &bucket.recovery {
        if timestamp <= recovery.covered_until {
            bucket.recovered_tokens = bucket.recovered_tokens.saturating_add(tokens);
        }
        for (span, recovered) in recovery
            .merged_balances
            .iter()
            .zip(&mut bucket.recovered_balances)
        {
            if span.started_at <= timestamp && timestamp <= span.covered_until {
                *recovered = recovered.saturating_add(tokens);
            }
        }
    }
    let date = timestamp.with_timezone(&Local).date_naive();
    if let Some(cost) = cost {
        add_priced_event(
            &mut bucket.accumulator,
            date,
            model,
            tokens,
            cost,
            source,
            cache_usage,
        );
    } else {
        if tokens == 0 {
            bucket.accumulator.mark_incomplete(date);
        } else {
            bucket
                .accumulator
                .add_unpriced_variant(date, tokens, model, source, cache_usage);
        }
        if unknown_model {
            bucket.accumulator.add_unknown_model(date, model);
        }
    }
}

#[cfg(test)]
fn build_cycle_history(
    buckets: Vec<CycleBucket>,
    now: DateTime<Utc>,
    source_note: &str,
) -> Vec<StoredResetCycle> {
    build_history(buckets, now, source_note, None)
}

fn build_history(
    buckets: Vec<CycleBucket>,
    now: DateTime<Utc>,
    source_note: &str,
    timeline: Option<&observations::Timeline>,
) -> Vec<StoredResetCycle> {
    buckets
        .into_iter()
        .filter_map(|mut bucket| {
            let had_snapshot = bucket.recovery.is_some();
            let recovery = bucket.recovery.unwrap_or(CycleRecovery {
                baseline_tokens: bucket.observed_tokens,
                covered_until: now,
                cutoff_is_quota_observation: false,
                boundary_conflict: false,
                uncertain_until: None,
                baseline_excludes_omp_image_usage: true,
                merged_balances: Vec::new(),
            });
            let missing_tokens = if had_snapshot {
                let missing = recovery
                    .baseline_tokens
                    .saturating_sub(bucket.recovered_tokens);
                recovery
                    .merged_balances
                    .iter()
                    .zip(bucket.recovered_balances)
                    .fold(missing, |sum, (span, recovered)| {
                        sum.saturating_add(span.tokens.saturating_sub(recovered))
                    })
            } else {
                0
            };
            if missing_tokens > 0 {
                bucket.accumulator.add_unpriced_variant(
                    bucket.started_at.with_timezone(&Local).date_naive(),
                    missing_tokens,
                    "Unattributed",
                    "Retained facts unavailable",
                    None,
                );
                let entry = bucket
                    .model_usage
                    .entry("unattributed".to_owned())
                    .or_insert_with(|| CycleModelUsage {
                        model: "Unattributed".to_owned(),
                        total_tokens: 0,
                        request_count: None,
                        cost_usd: None,
                        cost_complete: false,
                    });
                entry.total_tokens = entry.total_tokens.saturating_add(missing_tokens);
                // A recovered balance is not an observed request, even when it
                // shares the fallback model name with a real event.
                entry.request_count = None;
                entry.cost_complete = false;
            }
            let mut usage =
                cycle_period(bucket.accumulator, now, source_note, None).or_else(|| {
                    (had_snapshot || bucket.exhausted_at.is_some() || timeline.is_some()).then_some(
                        UsagePeriod {
                            tokens: 0,
                            estimated_cost_usd: Some(0.0),
                            estimated_limit_usd: None,
                            reference_limit_usd: None,
                            quota_used_percent: bucket.used_percent,
                            subscription_estimate: None,
                            cost_estimated: true,
                            estimate_complete: true,
                            model_breakdown: None,
                            unknown_models: Vec::new(),
                        },
                    )
                })?;
            if recovery.boundary_conflict {
                usage.estimate_complete = false;
                usage.estimated_limit_usd = None;
            }
            usage.quota_used_percent = bucket.used_percent;
            if let Some(timeline) = timeline {
                usage.estimated_limit_usd = None;
                if let Some(subtotal) = bucket.subscription.filter(|s| s.credits) {
                    let state = timeline
                        .estimates
                        .get(&bucket.scheduled_reset_at.timestamp_millis());
                    usage.subscription_estimate = Some(observations::project(
                        usage.estimated_cost_usd,
                        bucket.used_percent,
                        usage.estimate_complete,
                        state,
                        subtotal.cutoff_ms,
                        recovery.boundary_conflict,
                        // A retained balance without request times may fall on either side.
                        subtotal.interval_cost.filter(|_| missing_tokens == 0),
                    ));
                }
            }
            let mut model_usage: Vec<_> = bucket.model_usage.into_values().collect();
            model_usage.sort_by(|left, right| {
                right
                    .total_tokens
                    .cmp(&left.total_tokens)
                    .then_with(|| left.model.cmp(&right.model))
            });
            Some(StoredResetCycle {
                cycle: ResetCycleUsage {
                    started_at: bucket.started_at,
                    ended_at: bucket.ended_at,
                    scheduled_reset_at: bucket.scheduled_reset_at,
                    usage,
                    model_usage: (!model_usage.is_empty()).then_some(model_usage),
                },
                recovery,
                exhausted_at: bucket.exhausted_at,
            })
        })
        .collect()
}

fn current_weekly_period(
    cycles: &mut [StoredResetCycle],
    weekly_start: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    used_percent: Option<f64>,
) -> Option<UsagePeriod> {
    let start = weekly_start?;
    let cycle = cycles
        .iter_mut()
        .map(|record| &mut record.cycle)
        .find(|cycle| {
            cycle.started_at <= now
                && cycle.ended_at.is_none_or(|end| now < end)
                && (start == cycle.started_at
                    || (start > cycle.started_at && !cycle.usage.estimate_complete))
        })?;
    // Use the same recovered subtotal as history, including its missing balance.
    let usage = &mut cycle.usage;
    usage.quota_used_percent = used_percent;
    usage.estimated_limit_usd = None;
    Some(usage.clone())
}

fn weekly_fallback_period(
    accumulator: DailyUsageAccumulator,
    cycles: &[StoredResetCycle],
    weekly_start: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    source_note: &str,
    used_percent: Option<f64>,
) -> Option<UsagePeriod> {
    let start = weekly_start?;
    if cycles.iter().any(|record| {
        record.exhausted_at.is_some()
            && record.cycle.started_at <= now
            && record.cycle.ended_at.is_none_or(|end| start < end)
    }) {
        // A conflicting stored boundary can leave no authoritative current match.
        // Do not replace its exhaustion-aware subtotal with the unfiltered fallback.
        return None;
    }
    let mut period = accumulator.period(source_note)?;
    period.quota_used_percent = used_percent;
    Some(period)
}

pub(super) fn cycle_storage_key(credit_mode: bool) -> &'static str {
    if credit_mode {
        "weekly-credits-v1"
    } else {
        "weekly-api-v2"
    }
}

#[cfg(test)]
fn persist_cycles(
    storage: &Storage,
    account_identity: Option<&str>,
    mut cycles: Vec<StoredResetCycle>,
    credit_mode: bool,
) -> Result<Vec<ResetCycleUsage>, CodexError> {
    cycles.sort_by_key(|record| record.cycle.started_at);
    if let Some(identity) = account_identity {
        storage.save_reset_cycles("codex", identity, cycle_storage_key(credit_mode), &cycles)?;
    }
    cycles.reverse();
    Ok(cycles.into_iter().map(|record| record.cycle).collect())
}

fn quota_used_percent(quotas: &[QuotaWindow], id: &str) -> Option<f64> {
    quotas
        .iter()
        .find(|quota| quota.id == id)
        .map(|quota| quota.used_percent.clamp(0.0, 100.0))
}

fn cycle_period(
    accumulator: DailyUsageAccumulator,
    _now: DateTime<Utc>,
    source_note: &str,
    used_percent: Option<f64>,
) -> Option<UsagePeriod> {
    let mut period = accumulator.period(source_note)?;
    if let Some(used_percent) = used_percent.filter(|percent| *percent > 0.0) {
        period.quota_used_percent = Some(used_percent);
        period.estimated_limit_usd = period
            .estimated_cost_usd
            .filter(|cost| period.estimate_complete && *cost > 0.0)
            .map(|cost| cost / (used_percent / 100.0));
    }
    Some(period)
}

#[path = "rollout_evidence.rs"]
mod rollout_evidence;

type NativeRead = (
    Vec<TokenEvent>,
    observations::Evidence,
    Option<DateTime<Utc>>,
);

fn scan_codex_with_evidence(
    storage: &Storage,
    homes: &[PathBuf],
    account_identity: Option<&str>,
    expected_account_id: Option<&str>,
    from: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<NativeRead, CodexError> {
    rollout_evidence::scan(
        storage,
        homes,
        account_identity,
        expected_account_id,
        from,
        now,
    )
    .map_err(|error| match error {
        LogCacheError::Storage(_) => CodexError::Storage,
        LogCacheError::Encode(_) => CodexError::LocalUsage,
    })
}

#[cfg(test)]
fn scan_codex_events(
    storage: &Storage,
    homes: &[PathBuf],
    since_date: NaiveDate,
    account_identity: Option<&str>,
) -> Result<Vec<TokenEvent>, CodexError> {
    let (mut events, _, _) = scan_codex_with_evidence(
        storage,
        homes,
        account_identity,
        None,
        None,
        DateTime::UNIX_EPOCH,
    )?;
    events.retain(|event| event.timestamp.with_timezone(&Local).date_naive() >= since_date);
    Ok(events)
}

fn codex_homes(configured_home: Option<&OsStr>, home: &Path) -> Vec<PathBuf> {
    if let Some(configured_home) = configured_home.filter(|value| !value.is_empty()) {
        let configured_home = configured_home.to_string_lossy();
        if !configured_home.trim().is_empty() {
            return configured_home
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| expand_home(value, home))
                .collect();
        }
    }
    vec![home.join(".codex")]
}

fn expand_home(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        return home.to_path_buf();
    }
    if let Some(relative) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return home.join(relative);
    }
    PathBuf::from(value)
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

#[cfg(test)]
fn discover_session_files(homes: &[PathBuf]) -> Vec<PathBuf> {
    discover_rollouts(homes)
        .0
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

fn discover_rollouts(homes: &[PathBuf]) -> (Vec<(PathBuf, bool)>, bool) {
    let mut complete = !homes.is_empty();
    let mut output = Vec::new();
    let mut seen_directories = HashSet::new();
    for home in homes {
        let sources = [
            (home.join("sessions"), false),
            (home.join("archived_sessions"), true),
        ]
        .into_iter()
        .filter(|(path, _)| match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            _ => {
                complete = false;
                false
            }
        })
        .collect::<Vec<_>>();
        let sources = if sources.is_empty() {
            vec![(home.clone(), false)]
        } else {
            sources
        };
        let mut seen_relative = HashSet::new();
        for (source, archived) in sources {
            let Ok(source) = fs::canonicalize(source) else {
                complete = false;
                continue;
            };
            if !seen_directories.insert(source.clone()) {
                continue;
            }
            let mut source_files = WalkDir::new(&source)
                .follow_links(false)
                .into_iter()
                .filter_map(|entry| match entry {
                    Ok(entry) if entry.file_type().is_file() => Some(entry),
                    Ok(entry) if entry.file_type().is_dir() => None,
                    _ => {
                        complete = false;
                        None
                    }
                })
                .map(|entry| entry.into_path())
                .filter(|path| {
                    path.extension() == Some(OsStr::new("jsonl"))
                        || path
                            .file_name()
                            .and_then(OsStr::to_str)
                            .is_some_and(|name| name.ends_with(".jsonl.zst"))
                })
                .collect::<Vec<_>>();
            source_files.sort();
            for path in source_files {
                let relative = path.strip_prefix(&source).unwrap_or(&path).to_path_buf();
                if seen_relative.insert(relative) {
                    output.push((path, archived));
                } else {
                    // Keep the active copy, but cannot attest that both agree.
                    complete = false;
                }
            }
        }
    }
    (output, complete)
}

#[cfg(test)]
pub fn parse_jsonl(content: &str) -> Vec<TokenEvent> {
    parse_rollout(content, None).0
}

#[cfg(test)]
fn parse_rollout(
    content: &str,
    expected_account_id: Option<&str>,
) -> (Vec<TokenEvent>, super::observations::Evidence) {
    let (events, evidence, _) = parse_rollout_with_proof(content, expected_account_id);
    (events, evidence)
}

fn parse_rollout_with_proof(
    content: &str,
    expected_account_id: Option<&str>,
) -> (
    Vec<TokenEvent>,
    super::observations::Evidence,
    rollout_evidence::Claims,
) {
    let mut capture = rollout_evidence::Capture::new(expected_account_id);
    let mut current_model: Option<String> = None;
    let mut current_speed = Some(RequestSpeed::Standard);
    let mut cursor = rollout_fields::UsageCursor::default();
    let mut sessions = HashMap::new();
    let mut saw_session_meta = false;
    let mut session_id: Option<String> = None;
    let mut replay_gate: Option<ChildReplayGate> = None;
    let mut fork = false;
    let mut previous_count = None;
    let mut compacted = false;
    let mut context_snapshot: Option<&str> = None;
    let mut snapshot_turn: Option<String> = None;
    let mut events = Vec::new();

    for line in content.lines() {
        if line.trim().is_empty() {
            continue;
        }
        // The replacement history can be much larger than the rest of the
        // rollout. Inspect only its envelope, never nested transcript markers.
        if compacted || line.contains("\"compacted\"") {
            #[derive(Deserialize)]
            struct Envelope {
                #[serde(rename = "type")]
                kind: String,
            }
            match serde_json::from_str::<Envelope>(line).map(|row| row.kind) {
                Ok(kind) if kind == "compacted" => {
                    context_snapshot = None;
                    snapshot_turn = None;
                    compacted = replay_gate.is_none() && previous_count.is_some();
                    continue;
                }
                Ok(kind) if kind == "world_state" => continue,
                Ok(kind) if matches!(kind.as_str(), "turn_context" | "event_msg") => {}
                _ => compacted = false,
            }
        }
        // Validate unrelated records too, without materializing transcripts.
        if !line.contains("\"event_msg\"")
            && !line.contains("\"turn_context\"")
            && !line.contains("\"session_meta\"")
            && !(context_snapshot.is_some() && line.contains("\"turn_id\""))
            && !line.contains("\\u")
        {
            if !line.trim_start().starts_with('{')
                || serde_json::from_str::<serde::de::IgnoredAny>(line).is_err()
            {
                capture.incomplete();
                cursor.gap();
                previous_count = None;
                context_snapshot = None;
            }
            continue;
        }
        let Ok(object) = rollout_fields::parse(line) else {
            capture.incomplete();
            cursor.gap();
            previous_count = None;
            context_snapshot = None;
            compacted = false;
            continue;
        };
        let object_type = object.get("type").and_then(Value::as_str);
        let payload = object.get("payload");
        if object_type == Some("compacted") {
            context_snapshot = None;
            snapshot_turn = None;
            compacted = replay_gate.is_none() && previous_count.is_some();
            continue;
        }

        // The context and the first placeholder can each supply the turn.
        // Bind once, before accepting the snapshot. A later declaration
        // can confirm that binding, never replace it or bridge a new turn.
        if compacted || context_snapshot.is_some() {
            let turns = [
                object.get("turn_id"),
                payload.and_then(|v| v.get("turn_id")),
            ];
            if object_type == Some("turn_context") && turns.iter().all(Option::is_none) {
                context_snapshot = None;
            }
            for field in turns.into_iter().flatten() {
                if let Some(id) = field.as_str().filter(|id| !id.trim().is_empty()) {
                    if compacted && snapshot_turn.is_none() {
                        snapshot_turn = Some(id.to_owned());
                    }
                    if snapshot_turn.as_deref() == Some(id) {
                        continue;
                    }
                }
                context_snapshot = None;
                compacted = false;
                break;
            }
        }
        if object_type == Some("turn_context") {
            if replay_gate.is_none() {
                capture.context(&object);
            }
            if let Some(tier) = payload.and_then(service_tier) {
                current_speed = tier;
            }
            if let Some(model) = model_name(object.get("payload")) {
                current_model = Some(model);
            }
            continue;
        }

        if object_type == Some("session_meta") {
            previous_count = None;
            context_snapshot = None;
            compacted = false;
            if saw_session_meta && replay_gate.is_some() {
                continue;
            }
            capture.session(&object);
            let id = payload
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty());
            if saw_session_meta && id == session_id.as_deref() {
                continue;
            }
            if let Some(old) = session_id.take() {
                sessions.insert(old, std::mem::take(&mut cursor));
            }
            if saw_session_meta {
                cursor = id.and_then(|key| sessions.remove(key)).unwrap_or_default();
                current_model = None;
                current_speed = Some(RequestSpeed::Standard);
            }
            saw_session_meta = true;
            session_id = id.map(str::to_owned);
            fork = payload
                .and_then(|value| value.get("forked_from_id"))
                .and_then(Value::as_str)
                .is_some_and(|parent| !parent.trim().is_empty() && Some(parent) != id);
            if payload.is_some_and(is_child_session_meta) {
                replay_gate = Some(
                    // The payload marks session creation; the outer timestamp marks a
                    // later recorder write and can follow the child's first task start.
                    payload
                        .and_then(|value| value.get("timestamp"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .and_then(parse_log_timestamp)
                        .map(ChildReplayGate::CreatedAt)
                        .or_else(|| {
                            object
                                .get("timestamp")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .and_then(parse_log_timestamp)
                                .map(|timestamp| ChildReplayGate::StartedAt(timestamp.timestamp()))
                        })
                        .unwrap_or(ChildReplayGate::SelfTimedTaskStarted),
                );
            }
            continue;
        }

        let Some(payload) = payload else {
            compacted = false;
            context_snapshot = None;
            capture.incomplete();
            continue;
        };
        if object_type != Some("event_msg") {
            continue;
        }

        let payload_type = payload.get("type").and_then(Value::as_str);
        if payload_type == Some("thread_settings_applied") {
            context_snapshot = None;
            if replay_gate.is_none() {
                capture.context(&object);
            }
            // Fork initialization appends a snapshot owned by the new child after
            // copying its ancestor history. A copied parent snapshot cannot open it.
            if replay_gate.is_some()
                && session_id.as_deref().is_some_and(|session| {
                    !session.is_empty()
                        && payload.get("thread_id").and_then(Value::as_str) == Some(session)
                })
            {
                capture.context(&object);
                replay_gate = Some(ChildReplayGate::NextTaskStarted);
            }
            if let Some(tier) = service_tier(payload) {
                current_speed = tier;
            }
            continue;
        }
        let after_compaction = std::mem::take(&mut compacted);
        if !matches!(payload_type, Some("token_count" | "item_completed")) {
            context_snapshot = None;
        }

        if matches!(payload_type, Some("task_started" | "turn_started")) {
            if replay_gate.is_some_and(|gate| gate.is_cleared(payload, object.get("timestamp"))) {
                replay_gate = None;
            } else if replay_gate.is_some() && payload["started_at"].as_f64().is_none() {
                capture.incomplete();
            }
        }

        if replay_gate.is_some() && payload_type != Some("token_count") {
            continue;
        }
        let timestamp_raw = object
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::trim);
        let timestamp = timestamp_raw.and_then(parse_log_timestamp);
        let live = replay_gate.is_none()
            && capture.observe(&object, payload, timestamp, current_model.as_deref());
        if payload_type != Some("token_count") {
            continue;
        }
        let preceding = previous_count.take();
        let previous_snapshot = context_snapshot.take();
        let info = payload.get("info");
        let last = info
            .and_then(|value| value.get("last_token_usage"))
            .map(RawUsage::from_value);
        let totals = info
            .and_then(|value| value.get("total_token_usage"))
            .map(RawUsage::from_value);

        if info.is_none_or(Value::is_null) {
            continue;
        }
        // observe() above still records the quota sample, including when the
        // snapshot is not a new request. Do not move the baseline or the claim.
        // Older recorders can send the same context size again with updated
        // quota after item completion. Only the identical verified info is a
        // replay, never a changed counter, another turn or a new response.
        let retransmission = previous_snapshot.is_some_and(|line| {
            object.get("id").is_none()
                && payload.get("response_id").is_none()
                && payload.get("responseId").is_none()
                && rollout_fields::parse(line).is_ok_and(|prior| {
                    prior["payload"]["info"] == payload["info"]
                        && prior["payload"]["model"] == payload["model"]
                })
        });
        if live
            && (retransmission
                || (after_compaction && cursor.is_context_snapshot(preceding, &payload["info"])))
        {
            context_snapshot = Some(line);
            if let (Some(index), Some(at)) = (cursor.previous_request, timestamp) {
                capture.corrected(index, Some(at));
            }
            continue;
        }
        previous_count = (live && totals.is_some_and(|t| t.complete)).then_some(line);
        let timestamp_raw = timestamp_raw.unwrap_or_default();
        let response_id = payload
            .get("response_id")
            .or_else(|| payload.get("responseId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let entry_id = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let source_id = if let Some(response) = response_id {
            Some(
                usage_event_key(&("response", response))
                    .expect("Codex response identity is serializable"),
            )
        } else if let Some(session) = session_id.as_deref() {
            Some(
                usage_event_key(&("session", session, timestamp_raw, entry_id))
                    .expect("Codex session identity is serializable"),
            )
        } else {
            entry_id.map(|entry| {
                usage_event_key(&("entry", entry)).expect("Codex entry identity is serializable")
            })
        };
        let seen = source_id
            .as_ref()
            .is_some_and(|key| cursor.seen.contains(key));
        let inherited = fork && live && cursor.awaiting_absolute();
        let step = cursor.advance(
            last,
            totals,
            seen,
            response_id.is_some() || entry_id.is_some(),
            inherited,
        );
        if !live {
            if let Some(key) = source_id {
                cursor.seen.insert(key);
            }
            cursor.previous_request = None;
            continue;
        }
        let Some(timestamp) = timestamp else {
            cursor.previous_request = None;
            continue;
        };

        let usage = match step {
            rollout_fields::Step::Repeat {
                invalid,
                reconsider,
            } => {
                // A previous parser may have journaled this same snapshot
                // under a different row timestamp just because total changed.
                if reconsider && !seen {
                    capture.replay(timestamp, source_id);
                }
                if invalid {
                    capture.activity(timestamp);
                    if let Some(index) = cursor.previous_request {
                        capture.withdraw_price(&mut events[index]);
                        capture.disputed(timestamp);
                    } else {
                        capture.uncertain_activity(timestamp);
                    }
                }
                continue;
            }
            rollout_fields::Step::Gap => {
                if totals.is_some() && !seen {
                    capture.replay(timestamp, source_id);
                }
                capture.activity(timestamp);
                capture.uncertain_activity(timestamp);
                continue;
            }
            rollout_fields::Step::Charge(usage) => usage,
        };
        if inherited && usage.complete && totals.is_some_and(|total| total.total > usage.total) {
            capture.corrected(events.len(), None);
        }
        capture.activity(timestamp);
        // Empty replies are not requests. Malformed counts remain unpriced
        // even when no positive bucket could be recovered.
        if !usage.malformed
            && usage.input.unwrap_or(0) == 0
            && usage.cached.unwrap_or(0) == 0
            && usage.output.unwrap_or(0) == 0
            && usage.reasoning.unwrap_or(0) == 0
        {
            if usage.total != 0 || !usage.complete {
                capture.uncertain_activity(timestamp);
            }
            continue;
        }
        let parsed_model = model_name(Some(payload)).or_else(|| model_name(info));
        if parsed_model.is_none() && current_model.is_none() {
            capture.incomplete();
        }
        let model = resolve_model(parsed_model, &mut current_model);
        if response_id.is_none() && entry_id.is_none() {
            capture.check_anonymous_time(timestamp);
        }
        let event = TokenEvent {
            cache_usage: usage.cache_usage.filter(|_| usage.complete),
            source_id,
            timestamp,
            model,
            input: usage.input.unwrap_or_default(),
            cached: usage
                .cached
                .unwrap_or_default()
                .min(usage.input.unwrap_or_default()),
            cache_write_30m: usage.cache_write_30m.unwrap_or_default(),
            cache_write_12h: usage.cache_write_12h.unwrap_or_default(),
            usage_complete: usage.complete,
            speed_known: service_tier(payload).unwrap_or(current_speed).is_some(),
            output: usage.output.unwrap_or_default(),
            reasoning: usage.reasoning.unwrap_or_default(),
            total: usage.total,
            total_is_fallback: usage.total_is_fallback,
            speed: service_tier(payload)
                .unwrap_or(current_speed)
                .unwrap_or_default(),
        };
        capture.record(&event, payload, &object);
        if let Some(key) = &event.source_id {
            cursor.seen.insert(key.clone());
        }
        cursor.previous_request = Some(events.len());
        events.push(event);
    }
    let (evidence, claims) = capture.finish();
    (events, evidence, claims)
}

fn request_speed(tier: &str) -> Option<RequestSpeed> {
    match tier.trim() {
        "ultrafast" => Some(RequestSpeed::Ultrafast),
        "fast" | "priority" => Some(RequestSpeed::Fast),
        "default" | "standard" | "auto" => Some(RequestSpeed::Standard),
        _ => None,
    }
}

// Outer None means absent (legacy compatibility), inner None is explicit unknown/conflict.
fn service_tier(payload: &Value) -> Option<Option<RequestSpeed>> {
    let mut result = None;
    for value in [
        payload
            .get("thread_settings")
            .and_then(|settings| settings.get("service_tier")),
        payload.get("service_tier"),
    ]
    .into_iter()
    .flatten()
    {
        let speed = value.as_str().and_then(request_speed);
        if result.is_some_and(|previous| previous != speed) {
            return Some(None);
        }
        result = Some(speed);
    }
    result
}

#[derive(Debug, Clone, Copy)]
enum ChildReplayGate {
    CreatedAt(DateTime<Utc>),
    NextTaskStarted,
    StartedAt(i64),
    SelfTimedTaskStarted,
}

impl ChildReplayGate {
    fn is_cleared(self, payload: &Value, line_timestamp: Option<&Value>) -> bool {
        if matches!(self, Self::NextTaskStarted) {
            return true;
        }
        let Some(started_at) = payload.get("started_at").and_then(Value::as_f64) else {
            return false;
        };
        match self {
            Self::NextTaskStarted => unreachable!(),
            Self::CreatedAt(created_at) => {
                let created_millis = created_at.timestamp_millis();
                // started_at is only integer seconds in Codex. In its ambiguous
                // creation second, the submission's UUIDv7 provides milliseconds.
                // Equal milliseconds without the explicit child boundary remain
                // ambiguous, so neither the parent nor child is guessed in.
                started_at * 1000.0 > created_millis as f64
                    || (started_at >= created_at.timestamp() as f64
                        && payload
                            .get("turn_id")
                            .and_then(Value::as_str)
                            .and_then(uuid_v7_timestamp_millis)
                            .is_some_and(|millis| millis > created_millis))
            }
            Self::StartedAt(gate) => started_at >= gate as f64,
            Self::SelfTimedTaskStarted => line_timestamp
                .and_then(Value::as_str)
                .map(str::trim)
                .and_then(parse_log_timestamp)
                .is_some_and(|timestamp| started_at >= timestamp.timestamp() as f64),
        }
    }
}

fn uuid_v7_timestamp_millis(id: &str) -> Option<i64> {
    let bytes = id.as_bytes();
    if bytes.len() != 36
        || bytes[14] != b'7'
        || !matches!(bytes[19], b'8' | b'9' | b'a' | b'A' | b'b' | b'B')
        || !bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    let high = i64::from_str_radix(&id[..8], 16).ok()?;
    let low = i64::from_str_radix(&id[9..13], 16).ok()?;
    Some((high << 16) | low)
}

fn is_child_session_meta(payload: &Value) -> bool {
    has_non_null_value(payload.get("forked_from_id"))
        || has_non_null_value(payload.get("parent_thread_id"))
        || payload.get("thread_source").and_then(Value::as_str) == Some("subagent")
        || payload
            .get("source")
            .and_then(|source| source.get("subagent"))
            .is_some_and(|value| has_non_null_value(Some(value)))
}

fn has_non_null_value(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::String(value)) => !value.trim().is_empty(),
        Some(_) => true,
    }
}

#[path = "rollout_evidence_fields.rs"]
mod rollout_fields;
use rollout_fields::RawUsage;

fn model_name(value: Option<&Value>) -> Option<String> {
    model_label(value).map(str::to_owned)
}

fn model_label(value: Option<&Value>) -> Option<&str> {
    let value = value?;
    [
        value.get("model"),
        value.get("model_name"),
        value
            .get("metadata")
            .and_then(|metadata| metadata.get("model")),
    ]
    .into_iter()
    .flatten()
    .find_map(|value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn resolve_model(parsed: Option<String>, current_model: &mut Option<String>) -> String {
    if let Some(parsed) = parsed.as_ref() {
        *current_model = Some(parsed.clone());
    }
    parsed.or_else(|| current_model.clone()).unwrap_or_else(|| {
        *current_model = Some("gpt-5".into());
        "gpt-5".into()
    })
}

fn auto_review_fallback(timestamp: &DateTime<Utc>) -> &'static str {
    let date = timestamp.date_naive();
    [
        ((2026, 4, 23), "gpt-5.5"),
        ((2026, 3, 5), "gpt-5.4"),
        ((2026, 2, 5), "gpt-5.3-codex"),
        ((2025, 12, 11), "gpt-5.2-codex"),
        ((2025, 11, 13), "gpt-5.1-codex"),
        ((2025, 9, 15), "gpt-5-codex"),
        ((2025, 8, 7), "gpt-5"),
    ]
    .into_iter()
    .find(|((year, month, day), _)| {
        date >= NaiveDate::from_ymd_opt(*year, *month, *day).expect("valid release date")
    })
    .map(|(_, model)| model)
    .unwrap_or("gpt-5")
}

#[cfg(test)]
fn aggregate(events: Vec<TokenEvent>, now: DateTime<Utc>, pricing: &ModelPricing) -> UsageHistory {
    let mut accumulator = DailyUsageAccumulator::default();
    let mut session = DailyUsageAccumulator::default();
    let mut weekly = DailyUsageAccumulator::default();
    let mut cycles = Vec::new();
    aggregate_into(
        &events,
        now,
        pricing,
        &mut accumulator,
        None,
        &mut session,
        None,
        &mut weekly,
        &mut cycles,
    );
    accumulator.build(now, "From your Codex logs (estimated)")
}

#[allow(clippy::too_many_arguments)]
fn aggregate_into(
    events: &[TokenEvent],
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    accumulator: &mut DailyUsageAccumulator,
    session_start: Option<DateTime<Utc>>,
    session_accumulator: &mut DailyUsageAccumulator,
    weekly_start: Option<DateTime<Utc>>,
    weekly_accumulator: &mut DailyUsageAccumulator,
    cycle_buckets: &mut [CycleBucket],
) {
    let today = now.with_timezone(&Local).date_naive();
    let since = today.checked_sub_days(Days::new(29)).unwrap_or(today);
    let mut seen = HashSet::new();

    for event in events.iter().filter(|event| event.timestamp <= now) {
        // Empty/cancelled replies have no usage event, regardless of whether
        // this price basis happens to recognize their model.
        if event.usage_complete
            && event.total == 0
            && event.input == 0
            && event.cached == 0
            && event.output == 0
            && event.reasoning == 0
        {
            continue;
        }
        let key = (
            event.source_id.as_deref(),
            event.timestamp,
            event.model.as_str(),
        );
        if !seen.insert(key) {
            continue;
        }
        let cost = estimate_cost(event, pricing);
        let unknown_model =
            cost.is_none() && !model_has_rates(&event.timestamp, &event.model, pricing);
        add_cycle_event(
            cycle_buckets,
            event.timestamp,
            &event.model,
            event.total,
            cost,
            "Codex",
            unknown_model,
            event.cache_usage,
        );
        let date = event.timestamp.with_timezone(&Local).date_naive();
        let add = |accumulator: &mut DailyUsageAccumulator| {
            if let Some(cost) = cost {
                add_priced_event(
                    accumulator,
                    date,
                    &event.model,
                    event.total,
                    cost,
                    "Codex",
                    event.cache_usage,
                );
            } else if event.total == 0 {
                accumulator.mark_incomplete(date);
            } else {
                accumulator.add_unpriced_variant(
                    date,
                    event.total,
                    &event.model,
                    "Codex",
                    event.cache_usage,
                );
            }
            if unknown_model {
                accumulator.add_unknown_model(date, &event.model);
            }
        };
        if date >= since {
            add(accumulator);
        }
        if session_start.is_some_and(|start| event.timestamp >= start) {
            add(session_accumulator);
        }
        if weekly_start.is_some_and(|start| event.timestamp >= start) {
            add(weekly_accumulator);
        }
    }
}

fn add_priced_event(
    accumulator: &mut DailyUsageAccumulator,
    date: NaiveDate,
    model: &str,
    tokens: u64,
    cost: f64,
    source: &str,
    cache: Option<(u64, u64)>,
) {
    accumulator.add_variant(date, tokens, cost, model.trim(), source, cache);
}

fn estimate_cost(event: &TokenEvent, pricing: &ModelPricing) -> Option<f64> {
    if !event.speed_known || !event.usage_complete || event.reasoning > event.output {
        return None;
    }
    // A retained total without proof of omission must match the billable buckets.
    let billed_total = event.input.checked_add(event.output)?;
    let display_total = if event.total_is_fallback {
        billed_total.checked_add(event.reasoning)?
    } else {
        billed_total
    };
    if event.total != display_total {
        return None;
    }
    estimate_token_cost(
        &event.timestamp,
        &event.model,
        TokenBreakdown {
            input: event
                .input
                .checked_sub(event.cached)?
                .checked_sub(event.cache_write_30m)?
                .checked_sub(event.cache_write_12h)?,
            cache_read: event.cached,
            cache_write_5m: event.cache_write_30m,
            cache_write_12h: event.cache_write_12h,
            output: event.output,
            speed: event.speed,
            ..TokenBreakdown::default()
        },
        pricing,
    )
}

/// Whether the model has base rates for this display basis, independently of request speed.
pub(crate) fn model_has_rates(
    timestamp: &DateTime<Utc>,
    raw_model: &str,
    pricing: &ModelPricing,
) -> bool {
    let model = if raw_model.trim() == "codex-auto-review" {
        auto_review_fallback(timestamp)
    } else {
        raw_model.trim()
    };
    let canonical = pricing.canonical(model);
    let base = canonical
        .strip_suffix("-ultrafast")
        .or_else(|| canonical.strip_suffix("-fast"))
        .unwrap_or(canonical);
    if pricing.codex_credit_mode {
        crate::pricing::codex_credits::equivalent_usd(pricing, base, TokenBreakdown::default())
            .is_some()
    } else {
        pricing.resolve(base).is_some() || pricing.resolve(canonical).is_some()
    }
}

pub(crate) fn estimate_token_cost(
    timestamp: &DateTime<Utc>,
    raw_model: &str,
    tokens: TokenBreakdown,
    pricing: &ModelPricing,
) -> Option<f64> {
    let display_model = raw_model.trim();
    let model = if display_model == "codex-auto-review" {
        auto_review_fallback(timestamp)
    } else {
        display_model
    };
    let canonical = pricing.canonical(model);
    let (rate_model, suffix_speed) = if let Some(base) = canonical.strip_suffix("-ultrafast") {
        (base, RequestSpeed::Ultrafast)
    } else if let Some(base) = canonical.strip_suffix("-fast") {
        (base, RequestSpeed::Fast)
    } else {
        (canonical, RequestSpeed::Standard)
    };
    if pricing.codex_credit_mode
        || matches!(
            rate_model,
            "gpt-6.3-astra" | "gpt-6.2-astra" | "gpt-6.2-sol"
        )
    {
        return pricing.estimated_cost_at(canonical, tokens, true, *timestamp);
    }
    let rates = match pricing.resolve(rate_model) {
        Some(rates) => rates,
        None if suffix_speed == RequestSpeed::Fast && tokens.speed != RequestSpeed::Ultrafast => {
            // A catalog may contain only an already-priced Fast model.
            return codex_cost(
                ModelPricing::api_rates_at(
                    dated_base_model(rate_model),
                    pricing.resolve(canonical)?,
                    *timestamp,
                ),
                tokens,
                canonical,
                RequestSpeed::Standard,
            );
        }
        None => return None,
    };
    let speed = if tokens.speed == RequestSpeed::Standard {
        suffix_speed
    } else {
        tokens.speed
    };
    codex_cost(
        ModelPricing::api_rates_at(dated_base_model(rate_model), rates, *timestamp),
        tokens,
        rate_model,
        speed,
    )
}

fn codex_cost(
    mut rates: ModelRates,
    mut tokens: TokenBreakdown,
    model: &str,
    speed: RequestSpeed,
) -> Option<f64> {
    if let Some((input, output, cache_read)) = codex_long_context_rates(model) {
        rates.input_above_200k_per_million = Some(input);
        rates.output_above_200k_per_million = Some(output);
        rates.cache_read_above_200k_per_million = Some(cache_read);
        rates.cache_write_above_200k_per_million = Some(input * 1.25);
        rates.long_context_threshold_tokens = 272_000;
    }
    if codex_model_has_no_cache_discount(model) || !rates.cache_read_is_explicit {
        rates.cache_read_per_million = rates.input_per_million;
        rates.cache_read_above_200k_per_million = rates.input_above_200k_per_million;
    }
    rates.fast_multiplier = codex_priority_multiplier(model, rates);
    tokens.speed = speed;
    rates.cost_dollars(tokens, true)
}

fn codex_priority_multiplier(model: &str, rates: ModelRates) -> f64 {
    match dated_base_model(model) {
        "gpt-5.5" | "gpt-5.5-pro" => 2.5,
        "gpt-5.4" | "gpt-5.4-pro" | "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" => 2.0,
        _ if rates.fast_multiplier == 1.0 => 2.0,
        _ => rates.fast_multiplier,
    }
}

fn codex_model_has_no_cache_discount(model: &str) -> bool {
    matches!(dated_base_model(model), "gpt-5.4-pro" | "gpt-5.5-pro")
}

fn codex_long_context_rates(model: &str) -> Option<(f64, f64, f64)> {
    match dated_base_model(model) {
        "gpt-6-astra" => Some((20.0, 75.0, 2.0)),
        _ => None,
    }
}

fn dated_base_model(model: &str) -> &str {
    let bytes = model.as_bytes();
    if bytes.len() >= 11 {
        let suffix = &bytes[bytes.len() - 11..];
        if suffix[0] == b'-'
            && suffix[1..5].iter().all(u8::is_ascii_digit)
            && suffix[5] == b'-'
            && suffix[6..8].iter().all(u8::is_ascii_digit)
            && suffix[8] == b'-'
            && suffix[9..11].iter().all(u8::is_ascii_digit)
        {
            return &model[..model.len() - 11];
        }
    }
    if bytes.len() >= 9 {
        let suffix = &bytes[bytes.len() - 9..];
        if suffix[0] == b'-' && suffix[1..].iter().all(u8::is_ascii_digit) {
            return &model[..model.len() - 9];
        }
    }
    model
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, io, path::Path};

    use chrono::{Duration, Local, NaiveDate, TimeZone, Utc};
    use serde_json::json;
    use tempfile::tempdir;

    use super::{
        aggregate, aggregate_into, build_cycle_buckets, build_cycle_history, codex_homes,
        codex_priority_multiplier, cycle_period, discover_session_files, estimate_cost,
        estimate_token_cost, model_has_rates, parse_jsonl, scan_codex_events, usage_event_key,
        TokenEvent,
    };
    use crate::{
        pricing::{
            test_bundled_pricing, ModelPricing, ModelRates, PricingCatalog, PricingSupplement,
            RequestSpeed, TokenBreakdown,
        },
        providers::daily_usage::DailyUsageAccumulator,
        providers::log_usage::LogFileFingerprint,
        storage::Storage,
    };

    #[test]
    fn scanner_cache_buckets_exclude_output_and_preserve_zero_missing_and_weighted_days() {
        let now = Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap();
        let content = r#"{"type":"turn_context","payload":{"model":"gpt-6.1-sol","service_tier":"default"}}
{"timestamp":"2026-09-07T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":900,"total_tokens":1000}}}}
{"timestamp":"2026-09-06T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":900,"cached_input_tokens":0,"output_tokens":1,"total_tokens":901}}}}"#;
        let mut events = parse_jsonl(content);
        events.push(events[0].clone());
        let history = aggregate(events, now, &test_bundled_pricing());
        let today = history.today.unwrap().model_breakdown.unwrap().models;
        assert_eq!(
            (today[0].cache_read_tokens, today[0].prompt_tokens),
            (Some(20), Some(100))
        );
        let yesterday = history.yesterday.unwrap().model_breakdown.unwrap().models;
        assert_eq!(
            (yesterday[0].cache_read_tokens, yesterday[0].prompt_tokens),
            (Some(0), Some(900))
        );
        let models = history
            .last_30_days
            .unwrap()
            .model_breakdown
            .unwrap()
            .models;
        assert_eq!(
            (models[0].cache_read_tokens, models[0].prompt_tokens),
            (Some(20), Some(1_000))
        );
        let missing = content.replace(",\"cached_input_tokens\":20", "");
        let history = aggregate(parse_jsonl(&missing), now, &test_bundled_pricing());
        assert_eq!(
            history.today.unwrap().model_breakdown.unwrap().models[0].cache_read_tokens,
            None
        );
        assert_eq!(
            history
                .last_30_days
                .unwrap()
                .model_breakdown
                .unwrap()
                .models[0]
                .prompt_tokens,
            None
        );
    }

    #[test]
    fn astra_turn_tier_reprices_each_event_for_api_and_credits() {
        let now = Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap();
        let content = r#"{"type":"turn_context","payload":{"model":"gpt-6-astra","service_tier":"fast"}}
{"timestamp":"2026-09-07T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100000,"cached_input_tokens":20000,"output_tokens":1000,"reasoning_output_tokens":500,"total_tokens":101000}}}}
{"type":"turn_context","payload":{"model":"gpt-6-astra","service_tier":"default"}}
{"timestamp":"2026-09-07T10:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100000,"cached_input_tokens":20000,"output_tokens":1000,"total_tokens":101000}}}}"#;
        let events = parse_jsonl(content);
        assert_eq!(events[0].speed, RequestSpeed::Fast);
        assert_eq!(events[1].speed, RequestSpeed::Standard);
        let mut pricing = test_bundled_pricing();
        let api = aggregate(events.clone(), now, &pricing);
        pricing.codex_credit_mode = true;
        let credit = aggregate(events, now, &pricing);
        // Cached input is subtracted from input, reasoning is already part of output.
        assert!((api.today.unwrap().estimated_cost_usd.unwrap() - 2.61).abs() < 1e-9);
        assert!((credit.today.unwrap().estimated_cost_usd.unwrap() - 2.61).abs() < 1e-9);
        assert_eq!(api.daily[0].tokens, 202_000);
        assert_eq!(credit.daily[0].tokens, 202_000);
    }

    #[test]
    fn terra_6_1_turns_keep_long_context_api_separate_from_credits() {
        let now = Utc.with_ymd_and_hms(2026, 10, 28, 12, 0, 0).unwrap();
        let content = r#"{"type":"turn_context","payload":{"model":"openai-codex/gpt-6.1-terra-high","service_tier":"fast"}}
{"timestamp":"2026-10-28T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":272001,"cached_input_tokens":52001,"output_tokens":10000,"total_tokens":282001}}}}
{"type":"turn_context","payload":{"model":"gpt-6.1-terra","service_tier":"default"}}
{"timestamp":"2026-10-28T10:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":272000,"cached_input_tokens":52000,"output_tokens":10000,"total_tokens":282000}}}}"#;
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let source = sessions.join("terra.jsonl");
        fs::write(&source, content).unwrap();
        let database = directory.path().join("usage.db");
        let storage = Storage::open(&database).unwrap();
        let events = scan_codex_events(
            &storage,
            std::slice::from_ref(&home),
            NaiveDate::MIN,
            Some("account"),
        )
        .unwrap();
        assert_eq!(events.len(), 2);
        for event in &events {
            assert_eq!(
                event.speed,
                if event.input == 272_001 {
                    RequestSpeed::Fast
                } else {
                    RequestSpeed::Standard
                }
            );
        }
        let mut pricing = test_bundled_pricing();
        let api = aggregate(events.clone(), now, &pricing).today.unwrap();
        fs::remove_file(source).unwrap();
        drop(storage);
        let storage = Storage::open(&database).unwrap();
        let retained =
            scan_codex_events(&storage, &[home], NaiveDate::MIN, Some("account")).unwrap();
        assert_eq!(retained, events);
        pricing.codex_credit_mode = true;
        let credits = aggregate(retained, now, &pricing).today.unwrap();
        // Input includes cached tokens in Codex logs. The >272K request reprices
        // all API buckets once; purchased credits have no long-context premium.
        assert!((api.estimated_cost_usd.unwrap() - 1.3130002).abs() < 1e-9);
        assert!((credits.estimated_cost_usd.unwrap() - 0.8178001).abs() < 1e-9);
        assert!(api.estimate_complete);
        assert!(credits.estimate_complete);
        assert_eq!(api.tokens, 564_001);
        assert_eq!(credits.tokens, api.tokens);
    }

    #[test]
    fn codex_legacy_reasoning_total_requires_source_provenance() {
        let now = Utc.with_ymd_and_hms(2026, 8, 20, 12, 0, 0).unwrap();
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let source = sessions.join("legacy.jsonl");
        let rollout = r#"{"timestamp":"2026-08-20T12:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.6-sol-2026-07-09","response_id":"legacy-reasoning-total","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"reasoning_output_tokens":5,"total_tokens":115}}}}"#;
        fs::write(&source, rollout).unwrap();

        // The 29b66e9 wire payload for this rollout marked it complete but did
        // not store whether the 115 was reported or computed.
        let legacy = json!({
            "timestamp": "2026-08-20T12:00:00Z",
            "model": "gpt-5.6-sol-2026-07-09",
            "input": 100, "cached": 0, "output": 10, "reasoning": 5, "total": 115,
            "cache_write_30m": 0, "cache_write_12h": 0,
            "usage_complete": true, "speed_known": true, "cache_usage": null,
            "speed": "standard",
            "source_id": "bc555c11fbb6ac2fc5b41bffc5c3b37908ab6567424e61f3344c9d69b28e5513",
        });
        let database = directory.path().join("usage.db");
        let storage = Storage::open(&database).unwrap();
        storage
            .record_usage_events("codex", "account", 1, &[legacy], |event| {
                Ok(event["source_id"].as_str().unwrap().to_owned())
            })
            .unwrap();
        fs::remove_file(&source).unwrap();
        drop(storage);

        let assert_history = |storage: &Storage, tokens, cost: Option<f64>| {
            let events = scan_codex_events(
                storage,
                std::slice::from_ref(&home),
                NaiveDate::MIN,
                Some("account"),
            )
            .unwrap();
            let mut pricing = test_bundled_pricing();
            for credit_mode in [false, true] {
                pricing.codex_credit_mode = credit_mode;
                let history = aggregate(events.clone(), now, &pricing);
                assert!(history.unknown_models.is_empty());
                for period in [history.today.unwrap(), history.last_30_days.unwrap()] {
                    assert_eq!(period.tokens, tokens, "credits={credit_mode}");
                    assert_eq!(
                        period.estimate_complete,
                        cost.is_some(),
                        "credits={credit_mode}"
                    );
                    match cost {
                        Some(cost) => {
                            assert!((period.estimated_cost_usd.unwrap() - cost).abs() < 1e-12)
                        }
                        None => {
                            assert_eq!(period.estimated_cost_usd, None, "credits={credit_mode}")
                        }
                    }
                }
            }
        };
        let storage = Storage::open(&database).unwrap();
        assert_history(&storage, 115, None);
        fs::write(&source, rollout).unwrap();
        assert_history(&storage, 115, None);

        fs::write(&source, rollout.replace(",\"total_tokens\":115", "")).unwrap();
        assert_history(&storage, 115, Some(0.0008));
        fs::remove_file(&source).unwrap();
        drop(storage);
        let storage = Storage::open(&database).unwrap();
        assert_history(&storage, 115, Some(0.0008));

        fs::write(
            &source,
            rollout.replace("\"total_tokens\":115", "\"total_tokens\":0"),
        )
        .unwrap();
        assert_history(&storage, 0, None);
    }

    #[test]
    fn codex_pre_v11_astra_cache_needs_the_source_to_prove_a_fallback_total() {
        let now = Utc.with_ymd_and_hms(2026, 12, 12, 12, 0, 0).unwrap();
        for version in [9, 10] {
            for source_present in [false, true] {
                let directory = tempdir().unwrap();
                let home = directory.path().join("codex");
                fs::create_dir_all(home.join("sessions")).unwrap();
                let source = home.join("sessions/astra.jsonl");
                let rollout = json!({"timestamp":now,"type":"event_msg","payload":{
                    "type":"token_count","model":"gpt-6.3-astra","service_tier":"default",
                    "info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,
                        "reasoning_output_tokens":5}}}});
                fs::write(&source, rollout.to_string()).unwrap();
                let source = fs::canonicalize(source).unwrap();
                let fingerprint =
                    LogFileFingerprint::from_metadata(&fs::metadata(&source).unwrap()).unwrap();
                let database = directory.path().join("cache.db");
                let storage = Storage::open(&database).unwrap();
                let legacy = json!({"timestamp":now,"model":"gpt-6.3-astra","input":100,
                    "output":10,"cached":0,"reasoning":5,"total":115,"speed":"standard",
                    "speed_known":true,"usage_complete":true});
                storage
                    .save_log_events(
                        "codex",
                        &source,
                        fingerprint.size,
                        fingerprint.modified_nanos,
                        &json!({"schema_version":version,"events":[legacy]}).to_string(),
                    )
                    .unwrap();
                if !source_present {
                    fs::remove_file(&source).unwrap();
                }
                let assert_history = |storage: &Storage| {
                    let events = scan_codex_events(
                        storage,
                        std::slice::from_ref(&home),
                        NaiveDate::MIN,
                        None,
                    )
                    .unwrap();
                    for credits in [false, true] {
                        let mut pricing = test_bundled_pricing();
                        pricing.codex_credit_mode = credits;
                        let period = aggregate(events.clone(), now, &pricing)
                            .last_30_days
                            .unwrap();
                        assert_eq!(period.tokens, 115);
                        assert_eq!(period.estimate_complete, source_present);
                        if source_present {
                            assert!((period.estimated_cost_usd.unwrap() - 0.0012).abs() < 1e-12);
                        } else {
                            assert_eq!(period.estimated_cost_usd, None);
                        }
                    }
                };
                assert_history(&storage);
                if source_present {
                    fs::remove_file(&source).unwrap();
                }
                drop(storage);
                assert_history(&Storage::open(&database).unwrap());
            }
        }
    }

    #[test]
    fn scanner_preserves_reported_totals_and_only_prices_consistent_requests() {
        let at = |day| Utc.with_ymd_and_hms(2026, 8, day, 12, 0, 0).unwrap();
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let source = sessions.join("totals.jsonl");
        fs::write(&source, r#"{"type":"turn_context","payload":{"model":"gpt-5.6-sol-2026-07-09"}}
{"timestamp":"2026-08-19T12:00:00Z","type":"event_msg","payload":{"type":"token_count","response_id":"positive","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":999},"total_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-08-20T12:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"reasoning_output_tokens":5}}}}
{"timestamp":"2026-08-21T12:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"reasoning_output_tokens":5,"total_tokens":110}}}}
{"timestamp":"2026-08-23T12:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"unknown-cancelled-model","info":{"last_token_usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}}}}"#).unwrap();
        let zero_source = sessions.join("zero.jsonl");
        fs::write(&zero_source, r#"{"timestamp":"2026-08-22T12:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.6-sol-2026-07-09","response_id":"zero","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":0}}}}"#).unwrap();
        let zero_source = fs::canonicalize(zero_source).unwrap();
        let fingerprint =
            LogFileFingerprint::from_metadata(&fs::metadata(&zero_source).unwrap()).unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let zero_key = usage_event_key(&("response", "zero")).unwrap();
        let old_zero = json!({
            "source_id": zero_key, "timestamp": at(22), "model": "gpt-5.6-sol-2026-07-09",
            "input": 100, "output": 10, "cached": 0, "reasoning": 0, "total": 110,
        });
        let mut retained_conflict = old_zero.clone();
        retained_conflict["source_id"] = json!(usage_event_key(&("response", "retained")).unwrap());
        retained_conflict["timestamp"] = json!(at(18));
        retained_conflict["total"] = json!(999);
        // The previous parser both cached and journaled the conflicting zero as 110.
        storage
            .save_log_events(
                "codex",
                &zero_source,
                fingerprint.size,
                fingerprint.modified_nanos,
                &json!({"schema_version": 9, "events": [&old_zero]}).to_string(),
            )
            .unwrap();
        storage
            .record_usage_events(
                "codex",
                "account",
                1,
                &[old_zero, retained_conflict],
                |event| Ok(event["source_id"].as_str().unwrap().to_owned()),
            )
            .unwrap();
        let events = scan_codex_events(&storage, &[home], NaiveDate::MIN, Some("account")).unwrap();
        let zero = events
            .iter()
            .find(|event| event.source_id.as_deref() == Some(zero_key.as_str()))
            .unwrap();
        assert_eq!((zero.input, zero.output, zero.total), (100, 10, 0));

        let mut pricing = test_bundled_pricing();
        for credit_mode in [false, true] {
            pricing.codex_credit_mode = credit_mode;
            let history = aggregate(events.clone(), at(23), &pricing);
            assert!(history.today.is_none());
            assert!(history.unknown_models.is_empty());
            for (day, tokens, cost) in [
                (18, 999, None), // No remaining source, but the mismatch is still visible.
                (19, 999, None),
                (20, 115, Some(0.0008)),
                (21, 110, Some(0.0006)),
                (22, 0, None),
            ] {
                let date = at(day).with_timezone(&Local).date_naive().to_string();
                let daily = history
                    .daily
                    .iter()
                    .find(|entry| entry.date == date)
                    .unwrap();
                assert_eq!(daily.tokens, tokens, "{date}, credits={credit_mode}");
                assert_eq!(
                    daily.estimate_complete,
                    cost.is_some(),
                    "{date}, credits={credit_mode}"
                );
                match cost {
                    Some(cost) => assert!((daily.estimated_cost_usd.unwrap() - cost).abs() < 1e-12),
                    None => assert_eq!(daily.estimated_cost_usd, None),
                }
            }
            let month = history.last_30_days.unwrap();
            assert_eq!(month.tokens, 2_223);
            assert!(!month.estimate_complete);
            assert!((month.estimated_cost_usd.unwrap() - 0.0014).abs() < 1e-12);
        }
    }

    #[test]
    fn scanner_cumulative_conflicts_stay_partial_across_cycles_and_duplicate_rollouts() {
        let at = |minute| Utc.with_ymd_and_hms(2026, 8, 21, 12, minute, 0).unwrap();
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let sessions = home.join("sessions");
        let archive = home.join("archived_sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&archive).unwrap();
        let source = sessions.join("totals.jsonl");
        fs::write(&source, r#"{"type":"session_meta","payload":{"id":"cumulative-totals"}}
{"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}
{"timestamp":"2026-08-21T12:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-08-21T12:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":10},"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-08-21T12:02:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"output_tokens":20,"total_tokens":999}}}}
{"timestamp":"2026-08-21T12:03:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":300,"output_tokens":30,"total_tokens":0}}}}
{"timestamp":"2026-08-21T12:04:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":400,"output_tokens":40,"total_tokens":440},"last_token_usage":{"input_tokens":100,"output_tokens":10}}}}
{"timestamp":"2026-08-21T12:05:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":500,"output_tokens":50,"total_tokens":550}}}}"#).unwrap();
        fs::copy(&source, archive.join("copied-totals.jsonl")).unwrap();
        fs::write(sessions.join("replayed-conflict.jsonl"), r#"{"type":"session_meta","payload":{"id":"replayed-conflict"}}
{"type":"turn_context","payload":{"model":"gpt-5.6-sol"}}
{"timestamp":"2026-08-20T12:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":5,"total_tokens":115},"last_token_usage":{"input_tokens":100,"output_tokens":10,"reasoning_output_tokens":5,"total_tokens":115}}}}
{"timestamp":"2026-08-20T12:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":5},"last_token_usage":{"input_tokens":100,"output_tokens":10,"reasoning_output_tokens":5,"total_tokens":115}}}}"#).unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let events = scan_codex_events(&storage, &[home], NaiveDate::MIN, Some("account")).unwrap();
        let mut replayed = events.iter().filter(|event| event.timestamp < at(0));
        let request = replayed.next().unwrap();
        assert_eq!(request.timestamp, at(0) - Duration::days(1));
        assert_eq!(request.total, 115);
        assert!(replayed.next().is_none());
        let now = at(6);
        let mut pricing = test_bundled_pricing();
        for credit_mode in [false, true] {
            pricing.codex_credit_mode = credit_mode;
            let mut daily = DailyUsageAccumulator::default();
            let mut session = DailyUsageAccumulator::default();
            let mut weekly = DailyUsageAccumulator::default();
            // The earlier positive conflict is outside these cycle windows. The
            // zero conflict alone must prevent extrapolation from the usable subtotal.
            let start = at(3);
            let mut cycles = build_cycle_buckets(
                vec![super::omp_usage::QuotaCycleAnchor {
                    started_at: start,
                    scheduled_reset_at: start + Duration::days(7),
                    used_percent: 50.0,
                    exhausted_at: None,
                }],
                now,
            );
            aggregate_into(
                &events,
                now,
                &pricing,
                &mut daily,
                Some(start),
                &mut session,
                Some(start),
                &mut weekly,
                &mut cycles,
            );
            let history = daily.build(now, "test");
            let yesterday = history.yesterday.unwrap();
            assert_eq!(yesterday.tokens, 115);
            assert_eq!(yesterday.estimated_cost_usd, None);
            assert!(!yesterday.estimate_complete);
            let today = history.today.unwrap();
            // Keep the reported cumulative delta (999 - 110) unpriced.
            assert_eq!(today.tokens, 1_219);
            assert!(!today.estimate_complete);
            assert!((today.estimated_cost_usd.unwrap() - 0.0018).abs() < 1e-12);
            let cycles = build_cycle_history(cycles, now, "test");
            let cycle = &cycles[0].cycle;
            for period in [
                &cycle_period(session, now, "test", Some(50.0)).unwrap(),
                &cycle_period(weekly, now, "test", Some(50.0)).unwrap(),
                &cycle.usage,
            ] {
                assert_eq!(period.tokens, 220);
                assert!(!period.estimate_complete);
                assert_eq!(period.estimated_limit_usd, None);
                assert!((period.estimated_cost_usd.unwrap() - 0.0012).abs() < 1e-12);
            }
            let model = &cycle.model_usage.as_ref().unwrap()[0];
            assert_eq!(model.request_count, Some(3));
            assert!(!model.cost_complete);
        }
    }

    #[test]
    fn cumulative_display_fallbacks_do_not_change_valid_metered_deltas() {
        let now = Utc.with_ymd_and_hms(2026, 8, 20, 12, 0, 0).unwrap();
        let line = |at, input, output, (reasoning, reported): (u64, Option<u64>)| {
            let mut usage = json!({
                "input_tokens": input,
                "output_tokens": output,
                "reasoning_output_tokens": reasoning,
            });
            if let Some(total) = reported {
                usage["total_tokens"] = json!(total);
            }
            json!({"timestamp": at, "type": "event_msg", "payload": {
                "type": "token_count", "model": "gpt-5.6-sol-2026-07-09",
                "info": {"total_token_usage": usage},
            }})
        };
        let mut pricing = test_bundled_pricing();
        for (previous, next, tokens, priceable) in [
            ((0, Some(110)), (5, None), 115, true),
            ((5, None), (10, None), 115, true),
            ((5, Some(110)), (10, None), 115, true),
            ((5, None), (10, Some(220)), 110, true),
            ((5, Some(115)), (10, None), 115, false),
            ((5, None), (10, Some(230)), 115, false),
            ((5, None), (10, Some(0)), 0, false),
            ((5, Some(110)), (0, Some(220)), 110, false),
        ] {
            let events = parse_jsonl(&format!(
                "{}\n{}",
                line(now - Duration::days(1), 100, 10, previous),
                line(now, 200, 20, next),
            ));
            for credit_mode in [false, true] {
                pricing.codex_credit_mode = credit_mode;
                let today = aggregate(events.clone(), now, &pricing).today.unwrap();
                assert_eq!(today.tokens, tokens, "{previous:?} -> {next:?}");
                assert_eq!(
                    today.estimate_complete, priceable,
                    "{previous:?} -> {next:?}"
                );
                if priceable {
                    assert!((today.estimated_cost_usd.unwrap() - 0.0008).abs() < 1e-12);
                } else {
                    assert_eq!(today.estimated_cost_usd, None, "{previous:?} -> {next:?}");
                }
            }
        }
    }

    #[test]
    fn astra_63_separates_api_long_context_and_credits_without_ultrafast() {
        let mut pricing = test_bundled_pricing();
        let when = Utc.with_ymd_and_hms(2026, 12, 11, 20, 0, 0).unwrap();
        for credits in [false, true] {
            pricing.codex_credit_mode = credits;
            for (cached, api, credit_usd) in
                [(52_000, 3.0208, 2.1808), (52_001, 5.8416008, 2.1808004)]
            {
                let cost = |model, speed| {
                    super::estimate_token_cost(
                        &when,
                        model,
                        TokenBreakdown {
                            input: 100_000,
                            cache_read: cached,
                            cache_write_5m: 60_000,
                            cache_write_12h: 60_000,
                            output: 10_000,
                            speed,
                            ..Default::default()
                        },
                        &pricing,
                    )
                };
                for (model, speed, factor) in [
                    ("gpt-6.3-astra", RequestSpeed::Standard, 1.0),
                    ("openai/gpt-6.3-astra-xhigh", RequestSpeed::Fast, 2.0),
                    (
                        "openai-codex/gpt-6.3-astra-2026-12-11-max-fast",
                        RequestSpeed::Standard,
                        2.0,
                    ),
                    ("gpt-6.3-astra-fast-high", RequestSpeed::Fast, 2.0),
                ] {
                    let expected = if credits { credit_usd } else { api };
                    assert!(
                        (cost(model, speed).unwrap() - expected * factor).abs() < 1e-10,
                        "{model}"
                    );
                    assert_eq!(pricing.display_family(model), "gpt-6.3-astra");
                }
                assert_eq!(cost("gpt-6.3-astra", RequestSpeed::Ultrafast), None);
                assert_eq!(
                    cost("gpt-6.3-astra-ultrafast", RequestSpeed::Standard),
                    None
                );
                assert_eq!(cost("gpt-6.3-astra-fast", RequestSpeed::Ultrafast), None);
            }
        }
    }

    #[test]
    fn gpt_62_prices_retained_requests_at_their_timestamp_in_both_bases() {
        let mut pricing = test_bundled_pricing();
        let last_promo = Utc.with_ymd_and_hms(2027, 3, 1, 7, 59, 59).unwrap();
        let first_list = Utc.with_ymd_and_hms(2027, 3, 1, 8, 0, 0).unwrap();
        for credits in [false, true] {
            pricing.codex_credit_mode = credits;
            for (model, input_rate) in [("gpt-6.2-astra", 8.0), ("gpt-6.2-sol", 2.0)] {
                for cached in [52_000, 52_001] {
                    let tokens = TokenBreakdown {
                        input: 100_000,
                        cache_write_5m: 60_000,
                        cache_write_12h: 60_000,
                        cache_read: cached,
                        output: 10_000,
                        ..Default::default()
                    };
                    let cache_cost = cached as f64 * 0.05;
                    let expected = if credits {
                        (220_000.0 + cache_cost + 50_000.0) * input_rate
                    } else {
                        let prompt = 100_000.0 + 60_000.0 * 1.25 + 60_000.0 * 2.5 + cache_cost;
                        if cached == 52_000 {
                            (prompt + 50_000.0) * input_rate
                        } else {
                            (prompt * 2.0 + 75_000.0) * input_rate
                        }
                    } / 1_000_000.0;
                    for (when, ultra) in [(last_promo, 3.0), (first_list, 6.0)] {
                        for (suffix, speed, multiplier) in [
                            ("-high", RequestSpeed::Standard, 1.0),
                            ("-ultra-fast", RequestSpeed::Standard, 2.0),
                            ("-fast-max", RequestSpeed::Fast, 2.0),
                            ("-ultrafast", RequestSpeed::Fast, 2.0),
                            ("-ultrafast-ultra", RequestSpeed::Standard, ultra),
                            ("-max-ultrafast", RequestSpeed::Ultrafast, ultra),
                            ("-fast", RequestSpeed::Ultrafast, ultra),
                            ("", RequestSpeed::Ultrafast, ultra),
                        ] {
                            let alias = format!("openai-codex/{model}-2026-11-17{suffix}");
                            let tokens = TokenBreakdown { speed, ..tokens };
                            let cost = super::estimate_token_cost(&when, &alias, tokens, &pricing)
                                .unwrap();
                            assert!(
                                (cost - expected * multiplier).abs() < 1e-9,
                                "{alias} {speed:?} {when}, credits={credits}: {cost}"
                            );
                            assert_eq!(pricing.display_family(&alias), model);
                        }
                    }
                }
                assert!(super::estimate_token_cost(
                    &last_promo,
                    &format!("{model}-none"),
                    TokenBreakdown::default(),
                    &pricing
                )
                .is_none());
            }
        }
    }

    #[test]
    fn astra_api_long_context_threshold_is_strict_and_applies_once() {
        let pricing = test_bundled_pricing();
        let cost = |input| {
            super::estimate_token_cost(
                &Utc::now(),
                "gpt-6-astra",
                TokenBreakdown {
                    input,
                    output: 1_000,
                    ..Default::default()
                },
                &pricing,
            )
            .unwrap()
        };
        assert!((cost(272_000) - 2.77).abs() < 1e-9);
        assert!((cost(272_001) - 5.51502).abs() < 1e-9);
    }

    #[test]
    fn parses_last_usage_and_tracks_turn_model() {
        let content = r#"{"timestamp":"2026-07-10T08:00:00Z","type":"turn_context","payload":{"model":"gpt-5.5"}}
{"timestamp":"2026-07-10T08:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10,"reasoning_output_tokens":5,"total_tokens":115}}}}"#;
        let events = parse_jsonl(content);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model, "gpt-5.5");
        assert_eq!(events[0].total, 115);
        assert_eq!(events[0].cached, 20);
    }

    #[test]
    fn cumulative_totals_become_deltas() {
        let content = r#"{"timestamp":"2026-07-10T08:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-07-10T08:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":160,"output_tokens":20,"total_tokens":180}}}}"#;
        let events = parse_jsonl(content);
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].input, 60);
        assert_eq!(events[1].output, 10);
    }

    #[test]
    fn auto_review_keeps_its_model_name() {
        let content = r#"{"timestamp":"2026-03-10T08:00:00Z","type":"turn_context","payload":{"model":"codex-auto-review"}}
{"timestamp":"2026-03-10T08:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}}"#;
        let events = parse_jsonl(content);
        assert_eq!(events[0].model, "codex-auto-review");
    }

    #[test]
    fn auto_review_uses_fallback_rates_but_keeps_its_breakdown_label() {
        let now = Utc.with_ymd_and_hms(2026, 3, 10, 12, 0, 0).unwrap();
        let content = r#"{"timestamp":"2026-03-10T08:00:00Z","type":"turn_context","payload":{"model":"codex-auto-review"}}
{"timestamp":"2026-03-10T08:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100000,"output_tokens":100000,"total_tokens":200000}}}}"#;
        let pricing = ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("gpt-5.4".into(), ModelRates::new(2.0, 8.0))]),
                retrieved_at: None,
            },
            PricingCatalog::default(),
        );

        let history = aggregate(parse_jsonl(content), now, &pricing);
        let today = history.today.unwrap();
        let breakdown = today.model_breakdown.unwrap();

        assert_eq!(today.estimated_cost_usd, Some(1.0));
        assert!(today.unknown_models.is_empty());
        assert_eq!(breakdown.models.len(), 1);
        assert_eq!(breakdown.models[0].model, "codex-auto-review");
        assert_eq!(breakdown.models[0].cost_usd, Some(1.0));
    }

    #[test]
    fn subagent_replay_seeds_the_cumulative_baseline() {
        let content = r#"{"timestamp":"2026-05-12T08:03:00Z","type":"session_meta","payload":{"source":{"subagent":{"thread_spawn":true}}}}
{"timestamp":"2026-05-12T08:03:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":100,"output_tokens":200,"total_tokens":1200}}}}
{"timestamp":"2026-05-12T08:04:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1500,"cached_input_tokens":150,"output_tokens":300,"total_tokens":1800}}}}
{"timestamp":"2026-05-12T08:04:30Z","type":"event_msg","payload":{"type":"task_started","started_at":1}}
{"timestamp":"2026-05-12T08:05:00Z","type":"event_msg","payload":{"type":"task_started","started_at":9999999999}}
{"timestamp":"2026-05-12T08:06:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1600,"cached_input_tokens":160,"output_tokens":320,"total_tokens":1920}}}}"#;
        let events = parse_jsonl(content);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].input, 100);
        assert_eq!(events[0].cached, 10);
        assert_eq!(events[0].output, 20);
        assert_eq!(events[0].total, 120);
        let turns = parse_jsonl(&content.replace("task_started", "turn_started"));
        assert_eq!(turns, events);
    }

    #[test]
    fn child_without_a_live_task_emits_no_replayed_usage() {
        let content = r#"{"timestamp":"2026-05-12T08:03:00Z","type":"session_meta","payload":{"forked_from_id":"parent"}}
{"timestamp":"2026-05-12T08:04:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120},"total_token_usage":{"input_tokens":1000,"output_tokens":200,"total_tokens":1200}}}}"#;
        assert!(parse_jsonl(content).is_empty());
    }

    #[test]
    fn child_without_a_metadata_timestamp_opens_only_on_its_live_task() {
        let content = r#"{"type":"session_meta","payload":{"forked_from_id":"parent"}}
{"timestamp":"2026-05-12T08:03:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"output_tokens":200,"total_tokens":1200}}}}
{"timestamp":"2026-05-12T08:03:30Z","type":"event_msg","payload":{"type":"task_started","started_at":1}}
{"timestamp":"2026-05-12T08:04:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1500,"output_tokens":300,"total_tokens":1800}}}}
{"timestamp":"2026-05-12T08:05:00Z","type":"event_msg","payload":{"type":"task_started","started_at":9999999999}}
{"timestamp":"2026-05-12T08:06:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1600,"output_tokens":320,"total_tokens":1920}}}}"#;
        let events = parse_jsonl(content);

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].input, 100);
        assert_eq!(events[0].output, 20);
        assert_eq!(events[0].total, 120);
    }

    #[test]
    fn null_parent_metadata_keeps_root_session_usage() {
        let content = r#"{"timestamp":"2026-05-12T08:03:00Z","type":"session_meta","payload":{"forked_from_id":null,"parent_thread_id":" "}}
{"timestamp":"2026-05-12T08:04:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120}}}}"#;
        assert_eq!(parse_jsonl(content).len(), 1);
    }

    #[test]
    fn service_tier_is_attached_to_each_usage_event() {
        let content = r#"{"timestamp":"2026-07-10T08:00:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":" fast "}}}
{"timestamp":"2026-07-10T08:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-07-10T08:02:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","service_tier":"default"}}
{"timestamp":"2026-07-10T08:03:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":50,"output_tokens":5,"total_tokens":55}}}}"#;
        let events = parse_jsonl(content);
        assert_eq!(events[0].speed, RequestSpeed::Fast);
        assert_eq!(events[1].speed, RequestSpeed::Standard);
    }

    #[test]
    fn unchanged_cumulative_snapshot_is_not_counted_twice() {
        let content = r#"{"timestamp":"2026-07-10T08:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-07-10T08:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110},"total_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#;
        assert_eq!(parse_jsonl(content).len(), 1);
    }

    #[test]
    fn accepts_trimmed_timestamps_and_rejects_numeric_strings() {
        let content = r#"{"timestamp":" 2026-07-10T08:00:00Z ","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.5","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-07-10T08:01:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.5","info":{"last_token_usage":{"input_tokens":"100","output_tokens":"10","total_tokens":"110"}}}}"#;
        let events = parse_jsonl(content);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].total, 110);
        assert_eq!(
            (events[1].input, events[1].output, events[1].total),
            (0, 0, 0)
        );
        assert!(!events[1].usage_complete);
    }

    #[test]
    fn parses_cross_device_timestamp_offsets() {
        let content = r#"{"timestamp":"2026-07-15 15:00:00.123456+03:00","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.5","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#;
        let events = parse_jsonl(content);
        assert_eq!(
            events[0].timestamp.to_rfc3339(),
            "2026-07-15T12:00:00.123+00:00"
        );
    }

    #[test]
    fn codex_home_override_supports_multiple_comma_separated_paths() {
        let directory = tempdir().unwrap();
        let default_home = directory.path().join("home");
        let first = directory.path().join("codex-work");
        let second = directory.path().join("codex-personal");
        let configured = format!("{}, {}", first.display(), second.display());

        assert_eq!(
            codex_homes(Some(configured.as_ref()), &default_home),
            vec![first, second]
        );
        assert_eq!(
            codex_homes(Some("~/.codex-alt".as_ref()), &default_home),
            vec![default_home.join(".codex-alt")]
        );
        assert_eq!(
            codex_homes(None, &default_home),
            vec![default_home.join(".codex")]
        );
        assert_eq!(
            codex_homes(Some("  \t ".as_ref()), &default_home),
            vec![default_home.join(".codex")]
        );
    }

    #[test]
    fn active_sessions_win_over_matching_archived_paths() {
        let directory = tempdir().unwrap();
        let home = directory.path();
        let relative = "2026/07/rollout.jsonl";
        let active = home.join("sessions").join(relative);
        let archived = home.join("archived_sessions").join(relative);
        fs::create_dir_all(active.parent().unwrap()).unwrap();
        fs::create_dir_all(archived.parent().unwrap()).unwrap();
        fs::write(&active, "active").unwrap();
        fs::write(&archived, "archived").unwrap();

        assert_eq!(
            discover_session_files(&[home.to_path_buf()]),
            vec![fs::canonicalize(active).unwrap()]
        );
    }

    #[test]
    fn discovers_logs_under_a_symlinked_sessions_root() {
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let real_sessions = directory.path().join("real-sessions");
        let log = real_sessions.join("2026/07/rollout.jsonl");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(&log, "{}").unwrap();
        if create_directory_symlink(&real_sessions, &home.join("sessions")).is_err() {
            return;
        }

        assert_eq!(
            discover_session_files(&[home]),
            vec![fs::canonicalize(log).unwrap()]
        );
    }

    #[test]
    fn codex_distinct_sessions_revisions_appends_and_accounts_keep_real_usage() {
        fn journal(session: &str, input: u64, minute: u32) -> String {
            format!(
                "{}\n{}",
                serde_json::json!({"type": "session_meta", "payload": {"id": session}}),
                serde_json::json!({
                    "timestamp": format!("2026-07-10T08:{minute:02}:00Z"),
                    "type": "event_msg",
                    "payload": {"type": "token_count", "model": "gpt-5.5", "info": {
                        "last_token_usage": {"input_tokens": input, "output_tokens": 10, "total_tokens": input + 10}
                    }}
                }),
            )
        }
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let sessions = home.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let first = sessions.join("first.jsonl");
        let second = sessions.join("second.jsonl");
        fs::write(&first, journal("first-session", 100, 0)).unwrap();
        fs::write(&second, journal("second-session", 100, 0)).unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let since = NaiveDate::from_ymd_opt(2026, 7, 1).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 11, 12, 0, 0).unwrap();
        let pricing = test_bundled_pricing();
        let total = |account| {
            aggregate(
                scan_codex_events(&storage, std::slice::from_ref(&home), since, Some(account))
                    .unwrap(),
                now,
                &pricing,
            )
            .daily
            .iter()
            .map(|day| day.tokens)
            .sum::<u64>()
        };
        assert_eq!(total("account-a"), 220);
        fs::write(&first, journal("first-session", 130, 0)).unwrap();
        assert_eq!(total("account-a"), 250);
        fs::write(
            &first,
            format!(
                "{}\n{}",
                journal("first-session", 130, 0),
                journal("first-session", 45, 1)
            ),
        )
        .unwrap();
        fs::copy(&first, sessions.join("fork.jsonl")).unwrap();
        assert_eq!(total("account-a"), 305);
        assert_eq!(total("account-b"), 0);
        fs::write(
            &second,
            format!(
                "{}\n{}",
                journal("second-session", 100, 0),
                journal("second-session", 50, 2)
            ),
        )
        .unwrap();
        assert_eq!(total("account-b"), 60);
        assert_eq!(total("account-a"), 305);
        fs::write(&first, "").unwrap();
        fs::remove_file(sessions.join("fork.jsonl")).unwrap();
        fs::remove_file(&second).unwrap();
        assert_eq!(total("account-a"), 305);
        assert_eq!(total("account-b"), 60);
    }

    #[test]
    fn codex_recovers_compatible_deleted_source_cache_without_inventing_history() {
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        storage.save_log_events("codex", &home.join("sessions/deleted.jsonl"), 10, 20,
            r#"{"schema_version":4,"events":[{"timestamp":"2026-07-10T08:00:00Z","model":"gpt-5.5","input":100,"cached":0,"output":10,"reasoning":0,"total":110,"is_fast":false}]}"#).unwrap();
        let since = NaiveDate::from_ymd_opt(2026, 7, 1).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 11, 12, 0, 0).unwrap();
        let history = aggregate(
            scan_codex_events(&storage, std::slice::from_ref(&home), since, None).unwrap(),
            now,
            &test_bundled_pricing(),
        );
        assert_eq!(history.daily.iter().map(|day| day.tokens).sum::<u64>(), 110);
        let models = &history
            .last_30_days
            .as_ref()
            .unwrap()
            .model_breakdown
            .as_ref()
            .unwrap()
            .models;
        assert_eq!(models[0].cache_read_tokens, None);
        assert_eq!(models[0].prompt_tokens, None);
        let retained = aggregate(
            scan_codex_events(&storage, &[home], since, None).unwrap(),
            now,
            &test_bundled_pricing(),
        );
        assert_eq!(retained, history);
    }

    #[test]
    fn codex_usage_survives_archive_delete_and_restart() {
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let active = home.join("sessions/rollout.jsonl");
        let archived = home.join("archived_sessions/renamed.jsonl");
        let database = directory.path().join("usage-test.db");
        fs::create_dir_all(active.parent().unwrap()).unwrap();
        fs::create_dir_all(archived.parent().unwrap()).unwrap();
        fs::write(&active, r#"{"type":"session_meta","payload":{"id":"session-retention"}}
{"timestamp":"2026-07-10T08:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.5","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#).unwrap();
        let since = NaiveDate::from_ymd_opt(2026, 7, 1).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 11, 12, 0, 0).unwrap();
        let pricing = test_bundled_pricing();
        let storage = Storage::open(&database).unwrap();
        let original = aggregate(
            scan_codex_events(&storage, std::slice::from_ref(&home), since, None).unwrap(),
            now,
            &pricing,
        );
        assert_eq!(
            original.daily.iter().map(|day| day.tokens).sum::<u64>(),
            110
        );
        fs::copy(&active, &archived).unwrap();
        let copied = aggregate(
            scan_codex_events(&storage, std::slice::from_ref(&home), since, None).unwrap(),
            now,
            &pricing,
        );
        assert_eq!(copied, original);
        fs::remove_file(&active).unwrap();
        let moved = aggregate(
            scan_codex_events(&storage, std::slice::from_ref(&home), since, None).unwrap(),
            now,
            &pricing,
        );
        assert_eq!(moved, original);
        fs::remove_file(&archived).unwrap();
        drop(storage);
        let restarted = Storage::open(&database).unwrap();
        let retained = aggregate(
            scan_codex_events(&restarted, &[home], since, None).unwrap(),
            now,
            &pricing,
        );
        assert_eq!(retained, original);
    }

    #[test]
    fn scan_cache_picks_up_changed_and_new_logs_without_using_config_tier() {
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let sessions = home.join("sessions");
        let first = sessions.join("rollout-a.jsonl");
        let second = sessions.join("rollout-b.jsonl");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(home.join("config.toml"), "service_tier = \"priority\"").unwrap();
        fs::write(
            &first,
            r#"{"timestamp":"2026-07-10T08:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.5","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#,
        )
        .unwrap();
        let storage = Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap();
        let since = NaiveDate::from_ymd_opt(2026, 7, 1).unwrap();

        let initial =
            scan_codex_events(&storage, std::slice::from_ref(&home), since, None).unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].speed, RequestSpeed::Standard);

        fs::write(
            &first,
            r#"{"timestamp":"2026-07-10T08:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.5","info":{"last_token_usage":{"input_tokens":130,"output_tokens":10,"total_tokens":140}}}}"#,
        )
        .unwrap();
        fs::write(
            &second,
            r#"{"timestamp":"2026-07-10T09:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.5","info":{"last_token_usage":{"input_tokens":50,"output_tokens":5,"total_tokens":55}}}}"#,
        )
        .unwrap();

        let refreshed = scan_codex_events(&storage, &[home], since, None).unwrap();
        assert_eq!(refreshed.len(), 2);
        assert_eq!(refreshed.iter().map(|event| event.total).sum::<u64>(), 195);
        assert!(refreshed
            .iter()
            .all(|event| event.speed == RequestSpeed::Standard));
    }

    #[test]
    fn schema_six_recovers_ultrafast_from_source_and_keeps_it_after_deletion() {
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        fs::create_dir_all(home.join("sessions")).unwrap();
        let path = home.join("sessions/ultrafast.jsonl");
        fs::write(&path, r#"{"type":"turn_context","payload":{"model":"gpt-6-astra","service_tier":"ultrafast"}}
{"timestamp":"2026-07-10T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#).unwrap();
        let path = fs::canonicalize(path).unwrap();
        let fingerprint = LogFileFingerprint::from_metadata(&fs::metadata(&path).unwrap()).unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        storage.save_log_events("codex", &path, fingerprint.size, fingerprint.modified_nanos,
            r#"{"schema_version":5,"events":[{"timestamp":"2026-07-10T10:00:00Z","model":"gpt-6-astra","input":100,"cached":0,"output":10,"reasoning":0,"total":110,"is_fast":false}]}"#).unwrap();
        let events = scan_codex_events(
            &storage,
            std::slice::from_ref(&home),
            NaiveDate::MIN,
            Some("account"),
        )
        .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].speed, RequestSpeed::Ultrafast);
        fs::remove_file(path).unwrap();
        let retained =
            scan_codex_events(&storage, &[home], NaiveDate::MIN, Some("account")).unwrap();
        assert_eq!(retained, events);
    }

    #[test]
    fn schema_upgrade_reparses_cached_auto_review_events() {
        let directory = tempdir().unwrap();
        let home = directory.path().join("codex");
        let sessions = home.join("sessions");
        let path = sessions.join("rollout.jsonl");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            &path,
            r#"{"timestamp":"2026-03-10T08:00:00Z","type":"turn_context","payload":{"model":"codex-auto-review"}}
{"timestamp":"2026-03-10T08:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"output_tokens":5,"total_tokens":15}}}}"#,
        )
        .unwrap();
        let path = fs::canonicalize(path).unwrap();
        let fingerprint = LogFileFingerprint::from_metadata(&fs::metadata(&path).unwrap()).unwrap();
        let storage = Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap();
        storage
            .save_log_events(
                "codex",
                &path,
                fingerprint.size,
                fingerprint.modified_nanos,
                r#"{"schema_version":2,"events":[{"timestamp":"2026-03-10T08:01:00Z","model":"gpt-5.4","input":10,"cached":0,"output":5,"reasoning":0,"total":15,"is_fast":false}]}"#,
            )
            .unwrap();

        let events = scan_codex_events(
            &storage,
            &[home],
            NaiveDate::from_ymd_opt(2026, 3, 1).unwrap(),
            None,
        )
        .unwrap();

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].model, "codex-auto-review");
    }

    #[cfg(unix)]
    fn create_directory_symlink(target: &Path, link: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn create_directory_symlink(target: &Path, link: &Path) -> io::Result<()> {
        std::os::windows::fs::symlink_dir(target, link)
    }

    #[test]
    fn newly_priced_models_produce_a_complete_estimate() {
        let now = Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap();
        let content = r#"{"timestamp":"2026-07-10T08:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.6-sol","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#;
        let pricing = test_bundled_pricing();
        let history = aggregate(parse_jsonl(content), now, &pricing);
        assert_eq!(history.today.as_ref().unwrap().tokens, 110);
        assert!(history.today.as_ref().unwrap().estimated_cost_usd.is_some());
        assert!(history.today.as_ref().unwrap().estimate_complete);
        assert!(history.unknown_models.is_empty());
    }

    #[test]
    fn cycle_api_value_infers_the_full_allowance_from_used_share() {
        let now = Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap();
        let mut accumulator = DailyUsageAccumulator::default();
        accumulator.add_variant(now.date_naive(), 1_000, 25.0, "gpt-test", "Codex", None);

        let period = cycle_period(accumulator, now, "test", Some(20.0)).unwrap();
        assert_eq!(period.estimated_cost_usd, Some(25.0));
        assert_eq!(period.estimated_limit_usd, Some(125.0));
        assert_eq!(period.quota_used_percent, Some(20.0));
    }

    #[test]
    fn daybreak_uses_sol_rates_without_losing_its_breakdown_identity() {
        let now = Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap();
        let content = r#"{"timestamp":"2026-07-10T08:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-daybreak-blue-latest","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#;
        let pricing = test_bundled_pricing();
        let history = aggregate(parse_jsonl(content), now, &pricing);
        let today = history.today.as_ref().unwrap();
        assert_eq!(today.tokens, 110);
        assert_eq!(today.estimated_cost_usd, Some(0.0008));
        assert!(today.estimate_complete);
        assert_eq!(
            today.model_breakdown.as_ref().unwrap().models[0].model,
            "gpt-daybreak-blue-latest"
        );
        assert!(history.unknown_models.is_empty());
    }

    #[test]
    fn period_breakdown_retains_unpriced_tokens() {
        let now = Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap();
        let content = r#"{"timestamp":"2026-07-10T08:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.4","info":{"last_token_usage":{"input_tokens":1000,"output_tokens":100,"total_tokens":1100}}}}
{"timestamp":"2026-07-10T09:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-5.3-codex","info":{"last_token_usage":{"input_tokens":800,"output_tokens":100,"total_tokens":900}}}}
{"timestamp":"2026-07-10T10:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"future-unpriced-model","info":{"last_token_usage":{"input_tokens":400,"output_tokens":100,"total_tokens":500}}}}"#;
        let pricing = test_bundled_pricing();
        let history = aggregate(parse_jsonl(content), now, &pricing);
        let today = history.today.unwrap();
        let breakdown = today.model_breakdown.unwrap();

        assert_eq!(today.tokens, 2_500);
        assert_eq!(today.unknown_models, ["future-unpriced-model"]);
        assert_eq!(
            breakdown
                .models
                .iter()
                .map(|entry| entry.model.as_str())
                .collect::<Vec<_>>(),
            ["gpt-5.4", "gpt-5.3-codex", "Other"]
        );
        assert_eq!(breakdown.source_note, "From your Codex logs (estimated)");
    }

    #[test]
    fn unknown_only_usage_retains_tokens_without_inventing_cost() {
        let now = Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap();
        let content = r#"{"timestamp":"2026-07-10T10:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"future-unpriced-model","info":{"last_token_usage":{"input_tokens":400,"output_tokens":100,"total_tokens":500}}}}"#;
        let pricing = test_bundled_pricing();
        let history = aggregate(parse_jsonl(content), now, &pricing);

        let today = history.today.unwrap();
        assert_eq!(today.tokens, 500);
        assert_eq!(today.estimated_cost_usd, None);
        assert!(!today.estimate_complete);
        assert_eq!(history.last_30_days.unwrap().estimated_cost_usd, None);
        assert_eq!(history.daily[0].tokens, 500);
        assert_eq!(history.daily[0].estimated_cost_usd, None);
        assert_eq!(history.unknown_models, ["future-unpriced-model"]);
    }

    #[test]
    fn provider_fixture_parses_realistic_codex_jsonl() {
        let content = include_str!("../../../tests/fixtures/codex_session.jsonl");
        let events = parse_jsonl(content);
        assert_eq!(events.len(), 2);
        assert_eq!(events.iter().map(|event| event.total).sum::<u64>(), 225);
        assert!(events.iter().all(|event| event.model == "gpt-5.4"));
    }

    #[test]
    fn event_fast_tier_defaults_to_two_x_multiplier() {
        let pricing = ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("test-model".into(), ModelRates::new(2.0, 8.0))]),
                retrieved_at: None,
            },
            PricingCatalog::default(),
        );
        let event = TokenEvent {
            cache_write_30m: 0,
            cache_write_12h: 0,
            usage_complete: true,
            total_is_fallback: false,
            speed_known: true,
            cache_usage: None,
            source_id: None,
            timestamp: Utc::now(),
            model: "test-model".into(),
            input: 1_000_000,
            cached: 0,
            output: 0,
            reasoning: 0,
            total: 1_000_000,
            speed: RequestSpeed::Standard,
        };
        assert_eq!(estimate_cost(&event, &pricing), Some(2.0));
        assert_eq!(
            estimate_cost(
                &TokenEvent {
                    speed: RequestSpeed::Fast,
                    ..event
                },
                &pricing
            ),
            Some(4.0)
        );
    }

    #[test]
    fn missing_cache_rate_provenance_uses_full_input_price() {
        let mut inferred_rates = ModelRates::new(2.0, 8.0);
        inferred_rates.cache_read_is_explicit = false;
        let pricing = ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("test-model".into(), inferred_rates)]),
                retrieved_at: None,
            },
            PricingCatalog::default(),
        );
        let event = TokenEvent {
            cache_write_30m: 0,
            cache_write_12h: 0,
            usage_complete: true,
            total_is_fallback: false,
            speed_known: true,
            cache_usage: None,
            source_id: None,
            timestamp: Utc::now(),
            model: "test-model".into(),
            input: 1_000_000,
            cached: 1_000_000,
            output: 0,
            reasoning: 0,
            total: 1_000_000,
            speed: RequestSpeed::Standard,
        };

        assert_eq!(estimate_cost(&event, &pricing), Some(2.0));
    }

    #[test]
    fn pro_model_overrides_an_explicit_legacy_cache_discount() {
        let mut rates = ModelRates::new(2.0, 8.0);
        rates.cache_read_per_million = 0.2;
        let pricing = ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("gpt-5.5-pro".into(), rates)]),
                retrieved_at: None,
            },
            PricingCatalog::default(),
        );
        let event = TokenEvent {
            cache_write_30m: 0,
            cache_write_12h: 0,
            usage_complete: true,
            total_is_fallback: false,
            speed_known: true,
            cache_usage: None,
            source_id: None,
            timestamp: Utc::now(),
            model: "gpt-5.5-pro".into(),
            input: 100_000,
            cached: 100_000,
            output: 0,
            reasoning: 0,
            total: 100_000,
            speed: RequestSpeed::Standard,
        };

        assert_eq!(estimate_cost(&event, &pricing), Some(0.2));
    }

    #[test]
    fn codex_long_context_rates_start_above_272k_prompt_tokens() {
        let pricing = test_bundled_pricing();
        let event = |input| TokenEvent {
            cache_write_30m: 0,
            cache_write_12h: 0,
            usage_complete: true,
            total_is_fallback: false,
            speed_known: true,
            cache_usage: None,
            source_id: None,
            timestamp: Utc::now(),
            model: "gpt-5.4".into(),
            input,
            cached: 0,
            output: 0,
            reasoning: 0,
            total: input,
            speed: RequestSpeed::Standard,
        };

        assert!((estimate_cost(&event(272_000), &pricing).unwrap() - 0.68).abs() < 0.000_001);
        assert!((estimate_cost(&event(272_001), &pricing).unwrap() - 1.360_005).abs() < 0.000_001);
    }

    #[test]
    fn sol_uses_independent_api_and_credit_windows_with_fast_and_long_context() {
        let mut pricing = test_bundled_pricing();
        let tokens = TokenBreakdown {
            input: 300_000,
            output: 50_000,
            cache_read: 100_000,
            cache_write_5m: 100_000,
            speed: RequestSpeed::Fast,
            ..TokenBreakdown::default()
        };
        for (month, day, api, credits) in [
            (8, 20, 13.2, Some(7.1)),
            (8, 21, 9.96, Some(5.28)),
            (11, 21, 9.96, Some(5.28)),
            (11, 22, 9.96, None),
            (11, 30, 9.96, None),
            (12, 1, 13.2, None),
            (12, 3, 13.2, None),
            (12, 4, 13.2, Some(7.1)),
        ] {
            let at = Utc.with_ymd_and_hms(2026, month, day, 0, 0, 0).unwrap();
            for (credit_mode, expected) in [(false, Some(api)), (true, credits)] {
                pricing.codex_credit_mode = credit_mode;
                let native = estimate_token_cost(&at, "gpt-5.6-sol", tokens, &pricing);
                let fast_slug = pricing.estimated_cost_at("gpt-5.6-sol-fast", tokens, true, at);
                assert!(model_has_rates(&at, "gpt-5.6-sol", &pricing));
                for actual in [native, fast_slug] {
                    match (actual, expected) {
                        (Some(cost), Some(expected)) => assert!((cost - expected).abs() < 1e-12),
                        (None, None) => (),
                        _ => panic!("{at}, credits={credit_mode}: {actual:?} != {expected:?}"),
                    }
                }
            }
        }
    }

    #[test]
    fn terra_and_luna_use_historical_api_rates_but_do_not_guess_old_credits() {
        let mut pricing = test_bundled_pricing();
        let tokens = TokenBreakdown {
            input: 1_000_000,
            output: 1_000_000,
            ..TokenBreakdown::default()
        };
        let cut = Utc.with_ymd_and_hms(2026, 7, 30, 0, 0, 0).unwrap();
        let before = cut - chrono::Duration::seconds(1);
        for (model, old_api, list_api, list_credits) in [
            ("gpt-5.6-terra", 27.5, 22.0, 14.0),
            ("gpt-5.6-luna", 11.0, 2.2, 1.4),
        ] {
            for (credit_mode, old, list) in
                [(false, Some(old_api), list_api), (true, None, list_credits)]
            {
                pricing.codex_credit_mode = credit_mode;
                assert!(model_has_rates(&before, model, &pricing));
                match estimate_token_cost(&before, model, tokens, &pricing) {
                    Some(cost) => assert!((cost - old.unwrap()).abs() < 1e-12, "{model}"),
                    None => assert!(old.is_none(), "{model}"),
                }
                let cost = estimate_token_cost(&cut, model, tokens, &pricing).unwrap();
                assert!((cost - list).abs() < 1e-12, "{model}");
            }
        }
    }

    #[test]
    fn codex_priority_multiplier_matrix_overrides_generic_fast_prices() {
        let mut catalog_rates = ModelRates::new(2.0, 8.0);
        catalog_rates.fast_multiplier = 3.0;

        for model in ["gpt-5.5", "gpt-5.5-pro-20260423"] {
            assert_eq!(codex_priority_multiplier(model, catalog_rates), 2.5);
        }
        for model in [
            "gpt-5.4",
            "gpt-5.4-pro",
            "gpt-5.6-sol",
            "gpt-5.6-terra-2026-07-01",
            "gpt-5.6-luna",
        ] {
            assert_eq!(
                codex_priority_multiplier(model, catalog_rates),
                2.0,
                "{model}"
            );
        }
        assert_eq!(
            codex_priority_multiplier("future-model", catalog_rates),
            3.0
        );
        assert_eq!(
            codex_priority_multiplier("future-model", ModelRates::new(2.0, 8.0)),
            2.0
        );
    }

    #[test]
    fn fast_alias_uses_unscaled_base_rates_and_one_codex_multiplier() {
        let supplement = PricingSupplement::decode(
            br#"{"pricing":{},"fast_multipliers":{"gpt-5.5":2.5},"alias_rules":[]}"#,
        )
        .unwrap();
        let pricing = ModelPricing::new(
            supplement,
            PricingCatalog {
                entries: HashMap::from([("gpt-5.5".into(), ModelRates::new(2.0, 8.0))]),
                retrieved_at: None,
            },
            PricingCatalog::default(),
        );
        let event = TokenEvent {
            cache_write_30m: 0,
            cache_write_12h: 0,
            usage_complete: true,
            total_is_fallback: false,
            speed_known: true,
            cache_usage: None,
            source_id: None,
            timestamp: Utc::now(),
            model: "gpt-5.5-fast".into(),
            input: 100_000,
            cached: 0,
            output: 0,
            reasoning: 0,
            total: 100_000,
            speed: RequestSpeed::Fast,
        };

        assert_eq!(estimate_cost(&event, &pricing), Some(0.5));
    }

    #[test]
    fn fast_only_catalog_model_keeps_its_existing_rate_without_a_second_multiplier() {
        let pricing = ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog::default(),
            PricingCatalog {
                entries: HashMap::from([("vendor-model-fast".into(), ModelRates::new(6.0, 20.0))]),
                retrieved_at: None,
            },
        );
        let event = TokenEvent {
            cache_write_30m: 0,
            cache_write_12h: 0,
            usage_complete: true,
            total_is_fallback: false,
            speed_known: true,
            cache_usage: None,
            source_id: None,
            timestamp: Utc::now(),
            model: "vendor-model-fast".into(),
            input: 100_000,
            cached: 0,
            output: 0,
            reasoning: 0,
            total: 100_000,
            speed: RequestSpeed::Fast,
        };

        assert_eq!(estimate_cost(&event, &pricing), Some(0.6));
    }
}

#[cfg(test)]
mod speed_and_cycle_regressions {
    use super::*;
    use chrono::TimeZone;

    fn old_cycle(started_at: DateTime<Utc>, tokens: u64) -> ResetCycleUsage {
        let mut accumulator = DailyUsageAccumulator::default();
        accumulator.add_variant(
            started_at.with_timezone(&Local).date_naive(),
            tokens,
            999.0,
            "gpt-6-astra",
            "Codex",
            None,
        );
        ResetCycleUsage {
            started_at,
            ended_at: Some(started_at + chrono::Duration::days(6)),
            scheduled_reset_at: started_at + chrono::Duration::days(7),
            usage: cycle_period(accumulator, started_at, "old", Some(50.0)).unwrap(),
            model_usage: None,
        }
    }

    #[test]
    fn ultrafast_turn_and_event_override_survive_persistence_and_price_once() {
        let content = r#"{"type":"turn_context","payload":{"model":"gpt-6-astra","service_tier":"ultrafast"}}
{"timestamp":"2026-07-10T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}
{"timestamp":"2026-07-10T10:01:00Z","type":"event_msg","payload":{"type":"token_count","service_tier":"default","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#;
        let events = parse_jsonl(content);
        assert_eq!(events[0].speed, RequestSpeed::Ultrafast);
        assert_eq!(events[1].speed, RequestSpeed::Standard);
        let serialized = serde_json::to_value(&events[0]).unwrap();
        assert_eq!(serialized["speed"], "ultrafast");
        assert!(serialized.get("is_fast").is_none());
        assert_eq!(
            serde_json::from_value::<TokenEvent>(serialized.clone()).unwrap(),
            events[0]
        );
        let mut legacy = serialized;
        legacy.as_object_mut().unwrap().remove("speed");
        legacy["is_fast"] = Value::Bool(true);
        assert_eq!(
            serde_json::from_value::<TokenEvent>(legacy).unwrap().speed,
            RequestSpeed::Fast
        );
        let mut pricing = crate::pricing::test_bundled_pricing();
        for credit_mode in [false, true] {
            pricing.codex_credit_mode = credit_mode;
            let standard = estimate_cost(&events[1], &pricing).unwrap();
            let ultra = estimate_cost(&events[0], &pricing).unwrap();
            assert!((ultra - standard * 6.0).abs() < 1e-12);
            let mut alias = events[0].clone();
            alias.model.push_str("-ultrafast");
            assert_eq!(estimate_cost(&alias, &pricing), Some(ultra));
            alias.model = "gpt-5.5".into();
            assert_eq!(estimate_cost(&alias, &pricing), None);
        }
    }

    #[test]
    fn unpriced_tokens_survive_session_weekly_and_history_without_quota_extrapolation() {
        let now = Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap();
        let start = now - chrono::Duration::hours(5);
        let unknown = TokenEvent {
            cache_write_30m: 0,
            cache_write_12h: 0,
            usage_complete: true,
            total_is_fallback: false,
            speed_known: true,
            cache_usage: None,
            timestamp: now - chrono::Duration::hours(1),
            model: "gpt-5.5".into(),
            input: 100,
            cached: 0,
            output: 10,
            reasoning: 0,
            total: 110,
            speed: RequestSpeed::Ultrafast,
            source_id: Some("unknown".into()),
        };
        for mixed in [false, true] {
            let mut events = vec![unknown.clone()];
            if mixed {
                events.push(TokenEvent {
                    cache_usage: None,
                    speed: RequestSpeed::Standard,
                    source_id: Some("known".into()),
                    ..unknown.clone()
                });
            }
            let mut daily = DailyUsageAccumulator::default();
            let mut session = DailyUsageAccumulator::default();
            let mut weekly = DailyUsageAccumulator::default();
            let mut buckets = build_cycle_buckets(
                vec![omp_usage::QuotaCycleAnchor {
                    started_at: start,
                    scheduled_reset_at: start + chrono::Duration::days(7),
                    used_percent: 50.0,
                    exhausted_at: None,
                }],
                now,
            );
            aggregate_into(
                &events,
                now,
                &crate::pricing::test_bundled_pricing(),
                &mut daily,
                Some(start),
                &mut session,
                Some(start),
                &mut weekly,
                &mut buckets,
            );
            let historical = build_cycle_history(buckets, now, "test")
                .pop()
                .unwrap()
                .cycle
                .usage;
            for period in [
                daily.build(now, "test").today.unwrap(),
                cycle_period(session, now, "test", Some(50.0)).unwrap(),
                cycle_period(weekly, now, "test", Some(50.0)).unwrap(),
                historical,
            ] {
                assert_eq!(period.tokens, if mixed { 220 } else { 110 });
                assert_eq!(period.estimated_cost_usd.is_some(), mixed);
                assert!(!period.estimate_complete);
                assert_eq!(period.estimated_limit_usd, None);
                assert!(period.unknown_models.is_empty());
            }
        }
    }

    #[test]
    fn deleted_source_retained_facts_reprice_old_cycles_and_exclude_memory() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("usage.db");
        let storage = Storage::open(&database).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 10, 15, 12, 0, 0).unwrap();
        let omp_sessions = directory.path().join("omp/agent/sessions");
        fs::create_dir_all(&omp_sessions).unwrap();
        let memory_source = omp_sessions.join("memory.jsonl");
        fs::write(&memory_source, concat!(
            "{\"type\":\"session\",\"id\":\"memory-history\"}\n",
            "{\"type\":\"model_usage\",\"id\":\"known\",\"purpose\":\"memory\",\"timestamp\":\"2026-01-01T02:00:00Z\",\"provider\":\"openai-codex\",\"model\":\"gpt-6.1-sol\",\"serviceTier\":\"default\",\"usage\":{\"input\":279,\"output\":145,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":424}}\n",
            "{\"type\":\"model_usage\",\"id\":\"unknown\",\"purpose\":\"memory\",\"timestamp\":\"2026-01-01T03:00:00Z\",\"provider\":\"openai-codex\",\"model\":\"gpt-6.1-sol\",\"usage\":{\"input\":279,\"output\":145,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":424}}\n",
        )).unwrap();
        let scan_memory = |storage: &Storage, pricing: &ModelPricing| {
            omp_usage::scan_sessions_into(
                storage,
                omp_usage::SessionSource {
                    directory: &omp_sessions,
                    cache_key: "omp",
                    identity_key: "account",
                    label: "Oh My Pi",
                    allowed_models: &[],
                },
                now,
                pricing,
                None,
                None,
                &mut DailyUsageAccumulator::default(),
                &mut DailyUsageAccumulator::default(),
                &mut DailyUsageAccumulator::default(),
            )
            .unwrap()
        };
        let mut pricing = crate::pricing::test_bundled_pricing();
        assert_eq!(scan_memory(&storage, &pricing).events.len(), 2);
        let home = directory.path().join("codex");
        fs::create_dir_all(home.join("sessions")).unwrap();
        let source = home.join("sessions/old.jsonl");
        fs::write(&source, r#"{"timestamp":"2026-01-01T01:00:00Z","type":"event_msg","payload":{"type":"token_count","model":"gpt-6-astra","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}"#).unwrap();
        scan_codex_events(
            &storage,
            std::slice::from_ref(&home),
            NaiveDate::MIN,
            Some("account"),
        )
        .unwrap();
        fs::remove_file(source).unwrap();
        fs::remove_file(memory_source).unwrap();
        drop(storage);
        let storage = Storage::open(&database).unwrap();
        let events = scan_codex_events(&storage, &[home], NaiveDate::MIN, Some("account")).unwrap();
        assert_eq!(events.len(), 1);
        let original = old_cycle(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(), 958);
        for credit_mode in [false, true] {
            pricing.codex_credit_mode = credit_mode;
            let memory = scan_memory(&storage, &pricing);
            assert_eq!(memory.events.len(), 2);
            assert!(memory.events.iter().all(|event| event.cost == Some(0.0)));
            storage
                .save_reset_cycles(
                    "codex",
                    "account",
                    cycle_storage_key(credit_mode),
                    &[StoredResetCycle {
                        exhausted_at: None,
                        cycle: original.clone(),
                        recovery: CycleRecovery {
                            baseline_tokens: original.usage.tokens,
                            covered_until: now,
                            cutoff_is_quota_observation: false,
                            boundary_conflict: false,
                            uncertain_until: None,
                            baseline_excludes_omp_image_usage: false,
                            merged_balances: Vec::new(),
                        },
                    }],
                )
                .unwrap();
            let persisted = storage
                .load_reset_cycles("codex", "account", cycle_storage_key(credit_mode))
                .unwrap();
            let mut buckets = restore_cycle_buckets(Vec::new(), &persisted, now);
            let mut daily = DailyUsageAccumulator::default();
            aggregate_into(
                &events,
                now,
                &pricing,
                &mut daily,
                None,
                &mut DailyUsageAccumulator::default(),
                None,
                &mut DailyUsageAccumulator::default(),
                &mut buckets,
            );
            for event in &memory.events {
                add_cycle_event(
                    &mut buckets,
                    event.timestamp,
                    &event.model,
                    event.total,
                    event.cost,
                    "Oh My Pi",
                    false,
                    event.cache_usage,
                );
            }
            assert!(daily.build(now, "test").daily.is_empty());
            let rebuilt = build_cycle_history(buckets, now, "test");
            let saved = persist_cycles(&storage, Some("account"), rebuilt, credit_mode).unwrap();
            assert_eq!(saved[0].started_at, original.started_at);
            assert_eq!(saved[0].ended_at, original.ended_at);
            assert_eq!(saved[0].scheduled_reset_at, original.scheduled_reset_at);
            assert_eq!(
                saved[0].usage.estimated_cost_usd,
                estimate_cost(&events[0], &pricing)
            );
            assert!(saved[0].usage.estimate_complete);
            assert_eq!(saved[0].usage.tokens, 958);
            let models = saved[0].model_usage.as_ref().unwrap();
            assert_eq!(models.len(), 2);
            assert!(!models.iter().any(|model| model.model == "Unattributed"));
            let memory_model = models
                .iter()
                .find(|model| model.model == "gpt-6.1-sol")
                .unwrap();
            assert_eq!(memory_model.total_tokens, 848);
            assert_eq!(memory_model.request_count, Some(2));
            assert_eq!(memory_model.cost_usd, Some(0.0));
            assert!(memory_model.cost_complete);
            assert_eq!(
                models
                    .iter()
                    .map(|model| model.request_count.unwrap())
                    .sum::<u64>(),
                3
            );
        }
    }

    #[test]
    fn missing_historical_facts_preserve_tokens_and_boundaries_not_stale_amounts() {
        let now = Utc.with_ymd_and_hms(2026, 10, 15, 12, 0, 0).unwrap();
        let original = old_cycle(now - chrono::Duration::days(180), 110);
        let stored = StoredResetCycle {
            exhausted_at: None,
            cycle: original.clone(),
            recovery: CycleRecovery {
                baseline_tokens: original.usage.tokens,
                covered_until: now,
                cutoff_is_quota_observation: false,
                boundary_conflict: false,
                uncertain_until: None,
                baseline_excludes_omp_image_usage: false,
                merged_balances: Vec::new(),
            },
        };
        for recovered in [false, true] {
            let mut buckets = restore_cycle_buckets(Vec::new(), std::slice::from_ref(&stored), now);
            if recovered {
                add_cycle_event(
                    &mut buckets,
                    original.started_at,
                    "gpt-6-astra",
                    50,
                    Some(0.5),
                    "Codex",
                    false,
                    None,
                );
            }
            let cycles: Vec<_> = build_cycle_history(buckets, now, "test")
                .into_iter()
                .map(|record| record.cycle)
                .collect();
            assert_eq!(cycles.len(), 1);
            assert_eq!(cycles[0].ended_at, original.ended_at);
            assert_eq!(cycles[0].usage.tokens, 110);
            assert_eq!(cycles[0].usage.estimated_cost_usd, recovered.then_some(0.5));
            assert!(!cycles[0].usage.estimate_complete);
            assert_eq!(cycles[0].usage.estimated_limit_usd, None);
            assert!(cycles[0].usage.unknown_models.is_empty());
            assert_eq!(cycles[0].usage.quota_used_percent, Some(50.0));
            let models = cycles[0].model_usage.as_ref().unwrap();
            assert_eq!(
                models.iter().map(|model| model.total_tokens).sum::<u64>(),
                110
            );
            let unattributed = models
                .iter()
                .find(|model| model.model == "Unattributed")
                .unwrap();
            assert_eq!(unattributed.total_tokens, if recovered { 60 } else { 110 });
            assert_eq!(unattributed.request_count, None);
            if recovered {
                assert_eq!(
                    models
                        .iter()
                        .find(|model| model.model == "gpt-6-astra")
                        .unwrap()
                        .request_count,
                    Some(1)
                );
            }
        }
    }
}

#[cfg(test)]
mod model_classification_regressions {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn unsupported_speed_is_not_an_unknown_model_in_api_or_credit_dtos() {
        let now = Utc.with_ymd_and_hms(2026, 10, 15, 12, 0, 0).unwrap();
        let mut pricing = crate::pricing::test_bundled_pricing();
        for credit_mode in [false, true] {
            pricing.codex_credit_mode = credit_mode;
            for (model, known) in [
                ("gpt-5.5", true),
                ("gpt-5.5-ultrafast", true),
                ("gpt-6.1-terra", true),
                ("openai-codex/gpt-6.1-terra-high-ultrafast", true),
                ("missing-model", false),
            ] {
                assert_eq!(model_has_rates(&now, model, &pricing), known);
                let history = aggregate(
                    vec![TokenEvent {
                        cache_write_30m: 0,
                        cache_write_12h: 0,
                        usage_complete: true,
                        total_is_fallback: false,
                        speed_known: true,
                        cache_usage: None,
                        timestamp: now,
                        model: model.into(),
                        input: 100,
                        cached: 0,
                        output: 10,
                        reasoning: 0,
                        total: 110,
                        speed: RequestSpeed::Ultrafast,
                        source_id: None,
                    }],
                    now,
                    &pricing,
                );
                let dto = serde_json::to_value(history).unwrap();
                assert_eq!(dto["today"]["estimateComplete"], false);
                assert_eq!(dto["last30Days"]["estimateComplete"], false);
                assert_eq!(dto["today"]["tokens"], 110);
                assert!(dto["today"]["estimatedCostUsd"].is_null());
                assert_eq!(
                    dto["today"]["unknownModels"],
                    if known {
                        serde_json::json!([])
                    } else {
                        serde_json::json!([model])
                    }
                );
            }
        }
        pricing.codex_credit_mode = false;
        assert!(model_has_rates(&now, "gpt-5.3-codex", &pricing));
        pricing.codex_credit_mode = true;
        assert!(!model_has_rates(&now, "gpt-5.3-codex", &pricing));
    }
}

#[cfg(test)]
mod persistent_cycle_recovery_regressions {
    use super::*;
    use chrono::{Duration, TimeZone};
    use serde_json::json;

    fn day(value: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, value, 0, 0, 0).unwrap()
    }

    fn snapshot(tokens: u64, end: Option<DateTime<Utc>>) -> StoredResetCycle {
        StoredResetCycle {
            exhausted_at: None,
            cycle: ResetCycleUsage {
                started_at: day(1),
                ended_at: end,
                scheduled_reset_at: day(8),
                usage: UsagePeriod {
                    tokens,
                    estimated_cost_usd: Some(999.0),
                    estimated_limit_usd: Some(1998.0),
                    reference_limit_usd: None,
                    quota_used_percent: Some(50.0),
                    subscription_estimate: None,
                    cost_estimated: true,
                    estimate_complete: true,
                    model_breakdown: None,
                    unknown_models: Vec::new(),
                },
                model_usage: None,
            },
            recovery: CycleRecovery {
                baseline_tokens: tokens,
                covered_until: day(2),
                cutoff_is_quota_observation: false,
                boundary_conflict: false,
                uncertain_until: None,
                baseline_excludes_omp_image_usage: false,
                merged_balances: Vec::new(),
            },
        }
    }

    fn seed_legacy(path: &Path, record: &StoredResetCycle, credit_mode: bool) {
        drop(Storage::open(path).unwrap());
        let connection = rusqlite::Connection::open(path).unwrap();
        seed_cycle_payload(
            &connection,
            record,
            credit_mode,
            serde_json::to_value(&record.cycle).unwrap(),
        );
    }

    fn seed_cycle_payload(
        connection: &rusqlite::Connection,
        record: &StoredResetCycle,
        credit_mode: bool,
        payload: Value,
    ) {
        connection
            .execute(
                "INSERT INTO reset_cycle_usage
             (provider_id, identity_key, window_id, cycle_key, payload, updated_at)
             VALUES ('codex', 'account', ?1, ?2, ?3, ?4)",
                rusqlite::params![
                    cycle_storage_key(credit_mode),
                    record.cycle.started_at.timestamp().div_euclid(300),
                    serde_json::to_string(&payload).unwrap(),
                    record.recovery.covered_until.to_rfc3339(),
                ],
            )
            .unwrap();
    }

    // Every refresh opens a new connection, so these assertions exercise persisted
    // coverage, not a process-local balance or a source-note heuristic.
    fn refresh(
        path: &Path,
        now: DateTime<Utc>,
        events: &[(DateTime<Utc>, u64, Option<f64>)],
        anchors: Vec<omp_usage::QuotaCycleAnchor>,
        credit_mode: bool,
    ) -> (Vec<ResetCycleUsage>, Option<UsagePeriod>) {
        let storage = Storage::open(path).unwrap();
        let persisted = storage
            .load_reset_cycles("codex", "account", cycle_storage_key(credit_mode))
            .unwrap();
        let mut buckets = restore_cycle_buckets(anchors, &persisted, now);
        for &(timestamp, tokens, cost) in events {
            add_cycle_event(
                &mut buckets,
                timestamp,
                "gpt-6-astra",
                tokens,
                cost,
                "Codex",
                false,
                None,
            );
        }
        let mut rebuilt = build_cycle_history(buckets, now, "test");
        let weekly = current_weekly_period(&mut rebuilt, Some(day(1)), now, Some(50.0));
        let history = persist_cycles(&storage, Some("account"), rebuilt, credit_mode).unwrap();
        (history, weekly)
    }

    fn unpriced_tokens(period: &UsagePeriod) -> u64 {
        period
            .model_breakdown
            .iter()
            .flat_map(|breakdown| &breakdown.models)
            .filter(|model| model.cost_usd.is_none())
            .map(|model| model.total_tokens)
            .sum()
    }

    fn seed_image_fact(storage: &Storage, timestamp: DateTime<Utc>) {
        let model = omp_usage::OMP_CODEX_IMAGE_MODEL;
        let image = json!({
            "id": "old-image", "response_id": null, "timestamp": timestamp,
            "model": model, "input": 40, "output": 0, "cache_read": 0,
            "cache_write": 0, "cache_write_1h": 0, "total": 40,
            "entry_kind": "model_usage", "purpose": "image-gen"
        });
        storage
            .record_usage_events("omp", "account", 1, &[image], |_| {
                usage_event_key(&("entry", "old-image", timestamp, model))
            })
            .unwrap();
    }

    fn write_omp_text(sessions: &Path) -> PathBuf {
        fs::create_dir_all(sessions).unwrap();
        let path = sessions.join("text.jsonl");
        let text = json!({
            "type": "message", "id": "text-entry", "timestamp": day(2),
            "message": {
                "role": "assistant", "provider": "openai-codex", "model": "gpt-6-astra",
                "responseId": "text-response", "serviceTier": "default",
                "usage": {"input": 60, "output": 0, "totalTokens": 60}
            }
        });
        fs::write(
            &path,
            format!("{{\"type\":\"session\",\"id\":\"session\"}}\n{text}\n"),
        )
        .unwrap();
        path
    }

    fn refresh_omp(
        path: &Path,
        sessions: &Path,
        credit_mode: bool,
    ) -> (Vec<ResetCycleUsage>, Option<UsagePeriod>) {
        let storage = Storage::open(path).unwrap();
        let now = day(4);
        let mut pricing = crate::pricing::test_bundled_pricing();
        pricing.codex_credit_mode = credit_mode;
        let start = Some(day(1));
        let outcome = omp_usage::scan_sessions_into(
            &storage,
            omp_usage::SessionSource {
                directory: sessions,
                cache_key: "omp",
                identity_key: "account",
                label: OMP_USAGE_SOURCE,
                allowed_models: &[],
            },
            now,
            &pricing,
            start,
            start,
            &mut DailyUsageAccumulator::default(),
            &mut DailyUsageAccumulator::default(),
            &mut DailyUsageAccumulator::default(),
        )
        .unwrap();
        let persisted = storage
            .load_reset_cycles("codex", "account", cycle_storage_key(credit_mode))
            .unwrap();
        let anchors = vec![omp_usage::QuotaCycleAnchor {
            started_at: day(1),
            scheduled_reset_at: day(8),
            used_percent: 50.0,
            exhausted_at: None,
        }];
        let mut buckets = restore_cycle_buckets(anchors, &persisted, now);
        add_omp_cycle_events(&mut buckets, &outcome.events, &pricing);
        let mut rebuilt = build_cycle_history(buckets, now, "test");
        let weekly = current_weekly_period(&mut rebuilt, start, now, Some(50.0));
        let history = persist_cycles(&storage, Some("account"), rebuilt, credit_mode).unwrap();
        (history, weekly)
    }

    #[test]
    fn old_omp_image_usage_migrates_only_attested_baseline_tokens() {
        // An old refresh grouped unpriced image calls under Other once priced
        // text was present. Post-coverage image calls cannot erase missing text.
        for (baseline, stored_extra, timestamp, source, missing, closed) in [
            (100, 0, day(1), Some(OMP_USAGE_SOURCE), 0, false),
            (130, 0, day(2), Some(OMP_USAGE_SOURCE), 30, true),
            (100, 0, day(2), None, 40, false),
            (100, 0, day(2), Some("Codex"), 40, false),
            (100, 0, day(3), None, 40, true),
            (100, 40, day(3), Some(OMP_USAGE_SOURCE), 40, false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("usage.db");
            let sessions = directory.path().join("omp/sessions");
            write_omp_text(&sessions);
            let storage = Storage::open(&database).unwrap();
            seed_image_fact(&storage, timestamp);
            drop(storage);
            let mut original = snapshot(baseline, closed.then(|| day(3)));
            if let Some(source) = source {
                let mut usage = DailyUsageAccumulator::default();
                let date = day(1).with_timezone(&Local).date_naive();
                usage.add_variant(
                    date,
                    baseline + stored_extra - 40,
                    1.0,
                    "gpt-6-astra",
                    "Codex",
                    None,
                );
                usage.add_unpriced_variant(
                    timestamp.with_timezone(&Local).date_naive(),
                    40,
                    omp_usage::OMP_CODEX_IMAGE_MODEL,
                    source,
                    None,
                );
                original.cycle.usage = cycle_period(usage, day(4), "old", Some(50.0)).unwrap();
            }
            for credit_mode in [false, true] {
                let connection = rusqlite::Connection::open(&database).unwrap();
                let mut payload = serde_json::to_value(&original).unwrap();
                payload["_recovery"]
                    .as_object_mut()
                    .unwrap()
                    .remove("baseline_excludes_omp_image_usage");
                seed_cycle_payload(&connection, &original, credit_mode, payload);
                drop(connection);
                for _ in 0..2 {
                    let (cycles, weekly) = refresh_omp(&database, &sessions, credit_mode);
                    let cycle = &cycles[0];
                    assert_eq!(weekly.as_ref(), (!closed).then_some(&cycle.usage));
                    assert_eq!(cycle.usage.tokens, 60 + missing);
                    assert_eq!(unpriced_tokens(&cycle.usage), missing);
                    assert_eq!(cycle.usage.estimate_complete, missing == 0);
                    assert!(cycle.usage.estimated_limit_usd.is_none());
                    assert!(cycle.usage.unknown_models.is_empty());
                    let models = cycle.model_usage.as_ref().unwrap();
                    assert_eq!(models.len(), if missing == 0 { 1 } else { 2 });
                    assert_eq!(models[0].model, "gpt-6-astra");
                    assert_eq!(models[0].request_count, Some(1));
                    assert_eq!(models[0].total_tokens, 60);
                    assert!(models[0].cost_usd.is_some_and(|cost| cost > 0.0));
                    assert_eq!(cycle.usage.estimated_cost_usd, models[0].cost_usd);
                }
            }
        }
    }

    #[test]
    fn migrating_an_image_only_cycle_does_not_clear_its_boundary_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("usage.db");
        let mut original = snapshot(40, Some(day(3)));
        original.recovery.boundary_conflict = true;
        let mut usage = DailyUsageAccumulator::default();
        usage.add_unpriced_variant(
            day(1).with_timezone(&Local).date_naive(),
            40,
            omp_usage::OMP_CODEX_IMAGE_MODEL,
            OMP_USAGE_SOURCE,
            None,
        );
        original.cycle.usage = cycle_period(usage, day(4), "old", Some(50.0)).unwrap();
        let storage = Storage::open(&database).unwrap();
        storage
            .save_reset_cycles("codex", "account", cycle_storage_key(false), &[original])
            .unwrap();
        drop(storage);
        // No OMP scan: attested attribution survives missing logs or authentication.
        for _ in 0..2 {
            let (cycles, weekly) = refresh(&database, day(4), &[], Vec::new(), false);
            assert!(weekly.is_none());
            assert_eq!(cycles[0].usage.tokens, 0);
            assert!(!cycles[0].usage.estimate_complete);
            assert_eq!(cycles[0].usage.estimated_limit_usd, None);
            assert!(cycles[0].usage.unknown_models.is_empty());
        }
    }

    #[test]
    fn retained_old_omp_images_cannot_recover_missing_text_from_new_baselines() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("usage.db");
        let sessions = directory.path().join("omp/sessions");
        let text_path = fs::canonicalize(write_omp_text(&sessions)).unwrap();
        let storage = Storage::open(&database).unwrap();
        seed_image_fact(&storage, day(1));
        drop(storage);
        for credit_mode in [false, true] {
            let (history, _) = refresh_omp(&database, &sessions, credit_mode);
            assert_eq!(history[0].usage.tokens, 60);
            assert!(history[0].usage.estimate_complete);
        }
        fs::remove_file(&text_path).unwrap();
        let storage = Storage::open(&database).unwrap();
        storage.remove_log_events("omp", &text_path).unwrap();
        drop(storage);
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute(
                "DELETE FROM local_usage_events WHERE provider_id = 'omp' AND event_key = ?1",
                [usage_event_key(&("response", "text-response")).unwrap()],
            )
            .unwrap();
        drop(connection);
        for credit_mode in [false, true] {
            for _ in 0..2 {
                let (history, weekly) = refresh_omp(&database, &sessions, credit_mode);
                let cycle = &history[0];
                assert_eq!(weekly.as_ref(), Some(&cycle.usage));
                assert_eq!(cycle.usage.tokens, 60);
                assert_eq!(unpriced_tokens(&cycle.usage), 60);
                assert!(!cycle.usage.estimate_complete);
                assert_eq!(cycle.usage.estimated_limit_usd, None);
                assert!(cycle.usage.unknown_models.is_empty());
                let models = cycle.model_usage.as_ref().unwrap();
                assert_eq!(models.len(), 1);
                assert_eq!(models[0].model, "Unattributed");
                assert_eq!(models[0].request_count, None);
            }
        }
    }

    #[test]
    fn new_requests_do_not_consume_legacy_coverage_after_database_reopen() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.db");
        let original = snapshot(100, None);
        for credit_mode in [false, true] {
            seed_legacy(&path, &original, credit_mode);
            let mut events = Vec::new();
            for count in 0..=2 {
                if count > 0 {
                    events.push((day(2) + Duration::hours(count), 50, Some(0.5)));
                }
                let (history, weekly) = refresh(&path, day(3), &events, Vec::new(), credit_mode);
                let usage = &history[0].usage;
                assert_eq!(usage.tokens, 100 + count as u64 * 50);
                assert_eq!(unpriced_tokens(usage), 100);
                assert!(!usage.estimate_complete);
                assert_eq!(usage.estimated_limit_usd, None);
                assert_eq!(weekly.as_ref(), Some(usage));
                let models = history[0].model_usage.as_ref().unwrap();
                assert_eq!(
                    models.iter().map(|model| model.total_tokens).sum::<u64>(),
                    usage.tokens
                );
                let unknown = models
                    .iter()
                    .find(|model| model.model == "Unattributed")
                    .unwrap();
                assert_eq!(unknown.total_tokens, 100);
                assert_eq!(unknown.request_count, None);
                assert_eq!(
                    models
                        .iter()
                        .find(|model| model.model == "gpt-6-astra")
                        .map(|model| model.request_count),
                    (count > 0).then_some(Some(count as u64))
                );
                let reopened = Storage::open(&path)
                    .unwrap()
                    .load_reset_cycles("codex", "account", cycle_storage_key(credit_mode))
                    .unwrap();
                assert_eq!(
                    reopened[0].recovery,
                    CycleRecovery {
                        baseline_excludes_omp_image_usage: true,
                        ..original.recovery.clone()
                    }
                );
                assert_eq!(reopened[0].cycle.model_usage, history[0].model_usage);
            }
        }
    }

    #[test]
    fn recovered_pre_snapshot_facts_clear_only_the_original_balance() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.db");
        for credit_mode in [false, true] {
            seed_legacy(&path, &snapshot(100, None), credit_mode);
        }
        let new_events = [(day(3), 50, Some(0.5)), (day(4), 50, Some(0.5))];
        let (before, _) = refresh(&path, day(5), &new_events, Vec::new(), false);
        assert_eq!(before[0].usage.tokens, 200);
        assert_eq!(unpriced_tokens(&before[0].usage), 100);
        let recovered = [new_events[0], new_events[1], (day(2), 100, Some(1.0))];
        for _ in 0..2 {
            let (after, weekly) = refresh(&path, day(5), &recovered, Vec::new(), false);
            assert_eq!(after[0].usage.tokens, 200);
            assert_eq!(unpriced_tokens(&after[0].usage), 0);
            assert!(after[0].usage.estimate_complete);
            assert_eq!(after[0].usage.estimated_cost_usd, Some(2.0));
            assert_eq!(after[0].usage.estimated_limit_usd, None);
            assert_eq!(
                after[0].model_usage,
                Some(vec![CycleModelUsage {
                    model: "gpt-6-astra".into(),
                    total_tokens: 200,
                    request_count: Some(3),
                    cost_usd: Some(2.0),
                    cost_complete: true,
                }])
            );
            assert_eq!(weekly.as_ref(), Some(&after[0].usage));
        }
        let (credits, _) = refresh(&path, day(5), &new_events, Vec::new(), true);
        assert_eq!(unpriced_tokens(&credits[0].usage), 100);
        assert!(!credits[0].usage.estimate_complete);
    }

    #[test]
    fn current_week_and_history_share_recovered_partial_and_quota() {
        let original = snapshot(100, None);
        let mut buckets = restore_cycle_buckets(Vec::new(), &[original], day(3));
        add_cycle_event(
            &mut buckets,
            day(2),
            "gpt-6-astra",
            50,
            Some(0.5),
            "Codex",
            false,
            None,
        );
        let mut cycles = build_cycle_history(buckets, day(3), "test");
        // The live server percentage replaces the old percentage in both views.
        let weekly = current_weekly_period(&mut cycles, Some(day(1)), day(3), Some(25.0)).unwrap();
        assert_eq!(weekly, cycles[0].cycle.usage);
        assert_eq!(weekly.tokens, 100);
        assert!(!weekly.estimate_complete);
        assert_eq!(weekly.quota_used_percent, Some(25.0));
        assert_eq!(weekly.estimated_cost_usd, Some(0.5));
        assert_eq!(weekly.estimated_limit_usd, None);
    }

    #[test]
    fn conflicting_middle_anchor_keeps_closed_window_nonoverlapping() {
        let mut original = snapshot(200, Some(day(8)));
        original.recovery.covered_until = day(8);
        let anchors = [day(5), day(8) - Duration::minutes(2), day(8)]
            .map(|start| omp_usage::QuotaCycleAnchor {
                started_at: start,
                scheduled_reset_at: start + Duration::days(7),
                used_percent: 50.0,
                exhausted_at: None,
            })
            .to_vec();
        let mut buckets = restore_cycle_buckets(anchors, &[original], day(9));
        for (timestamp, tokens) in [(day(3), 100), (day(6), 100), (day(8), 20)] {
            add_cycle_event(
                &mut buckets,
                timestamp,
                "gpt-6-astra",
                tokens,
                Some(1.0),
                "Codex",
                false,
                None,
            );
        }
        let cycles = build_cycle_history(buckets, day(9), "test");
        assert_eq!(cycles.len(), 2);
        assert_eq!(cycles[0].cycle.started_at, day(1));
        assert_eq!(cycles[0].cycle.ended_at, Some(day(8)));
        assert_eq!(cycles[0].cycle.usage.tokens, 200);
        assert!(cycles[0].cycle.usage.estimate_complete);
        assert_eq!(cycles[1].cycle.started_at, day(8));
        assert_eq!(cycles[1].cycle.usage.tokens, 20);
        assert_eq!(
            cycles
                .iter()
                .map(|record| record.cycle.usage.tokens)
                .sum::<u64>(),
            220
        );
    }

    #[test]
    fn open_coverage_conflict_stays_partial_but_later_anchor_can_close_it() {
        let mut original = snapshot(100, None);
        original.recovery.covered_until = day(4);
        let anchor = |start| omp_usage::QuotaCycleAnchor {
            started_at: day(start),
            scheduled_reset_at: day(8),
            used_percent: 50.0,
            exhausted_at: None,
        };
        let mut buckets = restore_cycle_buckets(vec![anchor(3)], &[original], day(4));
        add_cycle_event(
            &mut buckets,
            day(2),
            "gpt-6-astra",
            100,
            Some(1.0),
            "Codex",
            false,
            None,
        );
        let mut cycles = build_cycle_history(buckets, day(4), "test");
        let weekly = current_weekly_period(&mut cycles, Some(day(3)), day(4), Some(50.0)).unwrap();
        assert_eq!(cycles.len(), 1);
        assert_eq!(weekly.tokens, 100);
        assert!(!weekly.estimate_complete);
        assert_eq!(weekly.estimated_limit_usd, None);
        let buckets = restore_cycle_buckets(vec![anchor(5)], &cycles, day(6));
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].ended_at, Some(day(5)));
        assert_eq!(buckets[1].started_at, day(5));
    }

    #[test]
    fn recovered_balance_keeps_unattributed_subtotal_but_not_cost_completeness() {
        for observed in [20, 100] {
            for cost in [None, Some(0.0), Some(0.25)] {
                let mut buckets = restore_cycle_buckets(Vec::new(), &[snapshot(100, None)], day(3));
                add_cycle_event(
                    &mut buckets,
                    day(2),
                    "  ",
                    observed,
                    cost,
                    "Oh My Pi",
                    false,
                    None,
                );
                let cycles = build_cycle_history(buckets, day(3), "test");
                assert_eq!(
                    cycles[0].cycle.model_usage,
                    Some(vec![CycleModelUsage {
                        model: "Unattributed".into(),
                        total_tokens: 100,
                        request_count: (observed == 100).then_some(1),
                        cost_usd: cost,
                        cost_complete: observed == 100 && cost.is_some(),
                    }])
                );
                let dto = serde_json::to_value(&cycles[0].cycle).unwrap();
                assert_eq!(
                    dto["modelUsage"][0]["requestCount"].is_null(),
                    observed < 100
                );
            }
        }
    }

    #[test]
    fn missing_costs_remain_null_partial_and_zero_clean() {
        for (baseline, known_tokens) in [(100, 0), (100, 50), (0, 0)] {
            let mut buckets =
                restore_cycle_buckets(Vec::new(), &[snapshot(baseline, None)], day(3));
            aggregate_into(
                &[TokenEvent {
                    cache_write_30m: 0,
                    cache_write_12h: 0,
                    usage_complete: true,
                    total_is_fallback: false,
                    speed_known: true,
                    cache_usage: None,
                    timestamp: day(2),
                    model: "missing-model".into(),
                    input: 0,
                    cached: 0,
                    output: 0,
                    reasoning: 0,
                    total: 0,
                    speed: RequestSpeed::Standard,
                    source_id: None,
                }],
                day(3),
                &crate::pricing::test_bundled_pricing(),
                &mut DailyUsageAccumulator::default(),
                None,
                &mut DailyUsageAccumulator::default(),
                None,
                &mut DailyUsageAccumulator::default(),
                &mut buckets,
            );
            if known_tokens > 0 {
                add_cycle_event(
                    &mut buckets,
                    day(2),
                    "gpt-6-astra",
                    known_tokens,
                    Some(0.5),
                    "Codex",
                    false,
                    None,
                );
            }
            let cycles = build_cycle_history(buckets, day(3), "test");
            if baseline == 0 {
                assert_eq!(cycles[0].cycle.model_usage, None);
            } else {
                assert!(!cycles[0]
                    .cycle
                    .model_usage
                    .as_ref()
                    .unwrap()
                    .iter()
                    .any(|model| { model.model == "missing-model" }));
            }
            let usage = &cycles[0].cycle.usage;
            assert_eq!(usage.tokens, baseline);
            assert_eq!(usage.estimate_complete, baseline == 0);
            assert!(usage.unknown_models.is_empty());
            assert_eq!(usage.estimated_limit_usd, None);
            assert_eq!(
                usage.estimated_cost_usd,
                if baseline == 0 {
                    Some(0.0)
                } else {
                    (known_tokens > 0).then_some(0.5)
                }
            );
            let dto = serde_json::to_value(usage).unwrap();
            assert_eq!(
                dto["estimatedCostUsd"].is_null(),
                baseline > 0 && known_tokens == 0
            );
        }
    }
}

#[cfg(test)]
mod cycle_model_usage_regressions {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn day(value: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, value, 0, 0, 0).unwrap()
    }

    fn anchors() -> Vec<omp_usage::QuotaCycleAnchor> {
        [day(1), day(8)]
            .map(|started_at| omp_usage::QuotaCycleAnchor {
                started_at,
                scheduled_reset_at: started_at + Duration::days(7),
                used_percent: 50.0,
                exhausted_at: None,
            })
            .to_vec()
    }

    #[test]
    fn weekly_cycle_does_not_infer_allowance_from_a_zero_total_conflict() {
        let mut buckets = build_cycle_buckets(anchors(), day(9));
        add_cycle_event(
            &mut buckets,
            day(1),
            "gpt-6-astra",
            100,
            Some(0.5),
            "Codex",
            false,
            None,
        );
        add_cycle_event(
            &mut buckets,
            day(2),
            "gpt-6-astra",
            0,
            None,
            OMP_USAGE_SOURCE,
            false,
            None,
        );
        let cycles = build_cycle_history(buckets, day(9), "test");
        let cycle = &cycles[0].cycle;
        assert_eq!(cycle.usage.tokens, 100);
        assert_eq!(cycle.usage.estimated_cost_usd, Some(0.5));
        assert_eq!(cycle.usage.estimated_limit_usd, None);
        assert!(!cycle.usage.estimate_complete);
        let model = &cycle.model_usage.as_ref().unwrap()[0];
        assert_eq!(model.request_count, Some(2));
        assert!(!model.cost_complete);
    }

    #[test]
    fn codex_cycle_models_are_complete_deduplicated_and_price_independent() {
        let event = |timestamp, model: &str, total, source: &str| TokenEvent {
            cache_write_30m: 0,
            cache_write_12h: 0,
            usage_complete: true,
            total_is_fallback: false,
            speed_known: true,
            cache_usage: None,
            timestamp,
            model: model.into(),
            input: total,
            cached: 0,
            output: 0,
            reasoning: 0,
            total,
            speed: RequestSpeed::Standard,
            source_id: Some(source.into()),
        };
        let mut events = vec![
            event(day(1), " GPT-6-ASTRA ", 100, "first"),
            event(day(2), "gpt-6-astra", 0, "second"),
            event(day(2), "gpt-6-astra", 50, "second"),
            event(
                day(1) - Duration::seconds(1),
                "outside-before",
                500,
                "before",
            ),
            event(day(8), "next-cycle", 20, "next"),
            event(
                day(9) + Duration::seconds(1),
                "outside-future",
                500,
                "future",
            ),
            event(day(2), "missing-model", 0, "empty-unknown"),
        ];
        // Enough small models to be folded by the ordinary cost breakdown.
        for index in 0..8 {
            let name = format!("small-model-{index}");
            events.push(event(day(2), &name, index + 1, &name));
        }
        let mut unpriced = event(day(3), "gpt-5.5", 10, "unsupported-speed");
        unpriced.speed = RequestSpeed::Ultrafast;
        events.push(unpriced);
        let mut zero_total = event(day(4), "gpt-6-astra", 0, "zero-total-with-usage");
        zero_total.input = 9;
        events.push(zero_total);
        events.extend(events.clone());
        let mut pricing = crate::pricing::test_bundled_pricing();
        let mut api_models = None;
        for credit_mode in [false, true] {
            pricing.codex_credit_mode = credit_mode;
            let mut buckets = build_cycle_buckets(anchors(), day(9));
            aggregate_into(
                &events,
                day(9),
                &pricing,
                &mut DailyUsageAccumulator::default(),
                None,
                &mut DailyUsageAccumulator::default(),
                None,
                &mut DailyUsageAccumulator::default(),
                &mut buckets,
            );
            let cycles = build_cycle_history(buckets, day(9), "test");
            assert_eq!(cycles.len(), 2);
            let cycle = &cycles[0].cycle;
            assert_eq!(cycle.usage.tokens, 196);
            let models = cycle.model_usage.as_ref().unwrap();
            assert_eq!(models.len(), 10);
            assert_eq!(
                models.iter().map(|model| model.total_tokens).sum::<u64>(),
                cycle.usage.tokens
            );
            assert_eq!(
                models
                    .iter()
                    .filter_map(|model| model.request_count)
                    .sum::<u64>(),
                12
            );
            assert_eq!(models[0].model, "GPT-6-ASTRA");
            assert_eq!(models[0].total_tokens, 150);
            assert_eq!(models[0].request_count, Some(3));
            let expected_cost: f64 = events[..events.len() / 2]
                .iter()
                .filter(|event| event.model.trim().eq_ignore_ascii_case("gpt-6-astra"))
                .filter_map(|event| estimate_cost(event, &pricing))
                .sum();
            assert_eq!(models[0].cost_usd, Some(expected_cost));
            // Case-folded attribution can combine an unrecognized price identity
            // with priced events; keep the subtotal without claiming completeness.
            assert!(!models[0].cost_complete);
            assert!(models
                .iter()
                .filter(|model| model.model != "GPT-6-ASTRA")
                .all(|model| model.cost_usd.is_none() && !model.cost_complete));
            assert!(models
                .windows(2)
                .all(|pair| pair[0].total_tokens >= pair[1].total_tokens));
            assert!(!models.iter().any(|model| model.model == "Other"));
            assert_eq!(
                cycles[1].cycle.model_usage,
                Some(vec![CycleModelUsage {
                    model: "next-cycle".into(),
                    total_tokens: 20,
                    request_count: Some(1),
                    cost_usd: None,
                    cost_complete: false,
                }])
            );
            let dto = serde_json::to_value(cycle).unwrap();
            assert_eq!(dto["modelUsage"][0]["requestCount"], 3);
            let counts: Vec<_> = models
                .iter()
                .map(|model| (model.model.clone(), model.total_tokens, model.request_count))
                .collect();
            if credit_mode {
                assert_eq!(Some(counts), api_models);
            } else {
                api_models = Some(counts);
            }
        }
    }

    #[test]
    fn cycle_model_subtotals_zero_and_unknown_costs_survive_each_basis_storage() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.db");
        let storage = Storage::open(&path).unwrap();
        for (credit_mode, cost) in [(false, 4.0), (true, 0.5)] {
            let mut buckets = build_cycle_buckets(anchors(), day(7));
            for (model, tokens, cost) in [
                ("priced-and-missing", 80, Some(cost)),
                ("PRICED-AND-MISSING", 20, None),
                ("priced-and-missing", 10, Some(cost / 2.0)),
                ("unknown", 10, None),
                ("free", 10, Some(0.0)),
            ] {
                add_cycle_event(
                    &mut buckets,
                    day(2),
                    model,
                    tokens,
                    cost,
                    "Codex",
                    false,
                    None,
                );
            }
            let saved = persist_cycles(
                &storage,
                Some("account"),
                build_cycle_history(buckets, day(7), "test"),
                credit_mode,
            )
            .unwrap();
            let models = saved[0].model_usage.as_ref().unwrap();
            let mixed = models
                .iter()
                .find(|model| model.model == "priced-and-missing")
                .unwrap();
            assert_eq!(mixed.total_tokens, 110);
            assert_eq!(mixed.request_count, Some(3));
            assert_eq!(mixed.cost_usd, Some(cost * 1.5));
            assert!(!mixed.cost_complete);
            let unknown = models
                .iter()
                .find(|model| model.model == "unknown")
                .unwrap();
            assert_eq!(unknown.cost_usd, None);
            assert!(!unknown.cost_complete);
            let free = models.iter().find(|model| model.model == "free").unwrap();
            assert_eq!(free.cost_usd, Some(0.0));
            assert!(free.cost_complete);
            assert_eq!(saved[0].usage.estimated_cost_usd, Some(cost * 1.5));
            assert!(!saved[0].usage.estimate_complete);
            let reopened = Storage::open(&path)
                .unwrap()
                .load_reset_cycles("codex", "account", cycle_storage_key(credit_mode))
                .unwrap();
            assert_eq!(reopened[0].cycle, saved[0]);
        }
        let reopened = Storage::open(&path).unwrap();
        let read_cost = |credit_mode| {
            reopened
                .load_reset_cycles("codex", "account", cycle_storage_key(credit_mode))
                .unwrap()[0]
                .cycle
                .model_usage
                .as_ref()
                .unwrap()[0]
                .cost_usd
        };
        assert_eq!(read_cost(false), Some(6.0));
        assert_eq!(read_cost(true), Some(0.75));
    }

    #[test]
    fn omp_cycle_counts_real_assistant_and_auxiliary_calls_once_after_retention() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let content = [
            serde_json::json!({"type":"session","id":"session"}),
            serde_json::json!({"type":"message","id":"main","timestamp":"2026-07-02T00:00:00Z",
                "message":{"role":"assistant","provider":"openai-codex","model":"gpt-6-astra",
                    "responseId":"response-main","serviceTier":"default",
                    "usage":{"input":100,"output":10,"totalTokens":110}}}),
            serde_json::json!({"type":"model_usage","id":"title","parentId":"main",
                "timestamp":"2026-07-02T00:01:00Z","purpose":"title","provider":"openai-codex",
                "model":"gpt-5-mini","serviceTier":"default","usage":{"input":3,"output":4,"totalTokens":7}}),
            serde_json::json!({"type":"model_usage","id":"memory","parentId":"main",
                "timestamp":"2026-07-02T00:02:00Z","purpose":"memory","provider":"openai-codex",
                "model":"gpt-5-mini","serviceTier":"default","usage":{"input":6,"output":7,"totalTokens":13}}),
            serde_json::json!({"type":"message","id":"empty","timestamp":"2026-07-02T00:03:00Z",
                "message":{"role":"assistant","provider":"openai-codex","model":"gpt-6-astra",
                    "usage":{"input":0,"output":0,"totalTokens":0}}}),
            serde_json::json!({"type":"message","id":"missing","timestamp":"2026-07-02T00:04:00Z",
                "message":{"role":"assistant","provider":"openai-codex","model":"gpt-6-astra"}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        fs::write(sessions.join("main.jsonl"), &content).unwrap();
        fs::write(sessions.join("fork.jsonl"), &content).unwrap();
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        let mut pricing = crate::pricing::test_bundled_pricing();
        let mut api_models = None;
        for credit_mode in [false, true] {
            pricing.codex_credit_mode = credit_mode;
            let outcome = omp_usage::scan_sessions_into(
                &storage,
                omp_usage::SessionSource {
                    directory: &sessions,
                    cache_key: "omp",
                    identity_key: "account",
                    label: "Oh My Pi",
                    allowed_models: &[],
                },
                day(9),
                &pricing,
                None,
                None,
                &mut DailyUsageAccumulator::default(),
                &mut DailyUsageAccumulator::default(),
                &mut DailyUsageAccumulator::default(),
            )
            .unwrap();
            assert_eq!(outcome.events.len(), 3);
            let main_cost = outcome
                .events
                .iter()
                .find(|event| event.model == "gpt-6-astra")
                .unwrap()
                .cost;
            let mini_costs: Vec<_> = outcome
                .events
                .iter()
                .filter(|event| event.model == "gpt-5-mini")
                .map(|event| event.cost)
                .collect();
            let mini_cost = mini_costs
                .iter()
                .flatten()
                .copied()
                .reduce(|sum, cost| sum + cost);
            assert!(main_cost.is_some());
            assert!(mini_cost.is_some());
            assert_eq!(mini_costs.iter().all(Option::is_some), !credit_mode);
            if credit_mode {
                assert_eq!(mini_cost, Some(0.0));
            }
            let mut buckets = build_cycle_buckets(anchors(), day(9));
            for event in outcome.events {
                add_cycle_event(
                    &mut buckets,
                    event.timestamp,
                    &event.model,
                    event.total,
                    event.cost,
                    "Oh My Pi",
                    false,
                    event.cache_usage,
                );
            }
            let cycles = build_cycle_history(buckets, day(9), "test");
            let cycle = &cycles[0].cycle;
            assert_eq!(cycle.usage.tokens, 130);
            assert_eq!(
                cycle.model_usage,
                Some(vec![
                    CycleModelUsage {
                        model: "gpt-6-astra".into(),
                        total_tokens: 110,
                        request_count: Some(1),
                        cost_usd: main_cost,
                        cost_complete: true,
                    },
                    CycleModelUsage {
                        model: "gpt-5-mini".into(),
                        total_tokens: 20,
                        request_count: Some(2),
                        cost_usd: mini_cost,
                        cost_complete: mini_costs.iter().all(Option::is_some),
                    },
                ])
            );
            let counts: Vec<_> = cycle
                .model_usage
                .as_ref()
                .unwrap()
                .iter()
                .map(|model| (model.model.clone(), model.total_tokens, model.request_count))
                .collect();
            if credit_mode {
                assert_eq!(Some(counts), api_models);
            } else {
                api_models = Some(counts);
            }
        }
    }
}

#[cfg(test)]
mod weekly_exhaustion_regressions {
    use super::*;
    use chrono::{Duration, TimeZone};
    use serde_json::json;

    fn day(value: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, value, 12, 0, 0).unwrap()
    }

    fn anchor(start: u32, cutoff: Option<DateTime<Utc>>) -> omp_usage::QuotaCycleAnchor {
        omp_usage::QuotaCycleAnchor {
            started_at: day(start),
            scheduled_reset_at: day(start) + Duration::days(7),
            used_percent: if cutoff.is_some() { 100.0 } else { 50.0 },
            exhausted_at: cutoff,
        }
    }

    fn event(timestamp: DateTime<Utc>, model: &str) -> TokenEvent {
        TokenEvent {
            cache_write_30m: 0,
            cache_write_12h: 0,
            usage_complete: true,
            total_is_fallback: false,
            speed_known: true,
            cache_usage: None,
            timestamp,
            model: model.into(),
            input: 100,
            cached: 0,
            output: 0,
            reasoning: 0,
            total: 100,
            speed: RequestSpeed::Standard,
            source_id: None,
        }
    }

    fn assert_breakdown_cost(period: &UsagePeriod, expected: f64) {
        let breakdown = period.model_breakdown.as_ref().unwrap();
        assert_eq!(
            breakdown
                .models
                .iter()
                .filter_map(|model| model.cost_usd)
                .sum::<f64>(),
            expected
        );
        let variants: Vec<_> = breakdown
            .models
            .iter()
            .flat_map(|model| model.variants.iter().flatten())
            .collect();
        assert_eq!(
            variants
                .iter()
                .map(|variant| variant.total_tokens)
                .sum::<u64>(),
            period.tokens
        );
        assert_eq!(
            variants
                .iter()
                .filter_map(|variant| variant.cost_usd)
                .sum::<f64>(),
            expected
        );
    }

    #[test]
    fn cutoff_preserves_equal_timestamp_totals_and_session_but_excludes_extra_costs() {
        let events = [
            event(day(2), "gpt-6-astra"),
            event(day(3), "gpt-6-astra"),
            event(day(3) + Duration::milliseconds(1), "gpt-6-astra"),
            event(day(4), "unknown-after-exhaustion"),
        ];
        for credit_mode in [false, true] {
            let mut pricing = crate::pricing::test_bundled_pricing();
            pricing.codex_credit_mode = credit_mode;
            let mut daily = DailyUsageAccumulator::default();
            let mut session = DailyUsageAccumulator::default();
            let mut buckets = build_cycle_buckets(vec![anchor(1, Some(day(3)))], day(5));
            aggregate_into(
                &events,
                day(5),
                &pricing,
                &mut daily,
                Some(day(1)),
                &mut session,
                Some(day(1)),
                &mut DailyUsageAccumulator::default(),
                &mut buckets,
            );
            let unit_cost = estimate_cost(&events[0], &pricing).unwrap();
            let mut cycles = build_cycle_history(buckets, day(5), "test");
            let weekly =
                current_weekly_period(&mut cycles, Some(day(1)), day(5), Some(100.0)).unwrap();
            assert_eq!(weekly, cycles[0].cycle.usage);
            assert_eq!(weekly.tokens, 400);
            assert_eq!(weekly.estimated_cost_usd, Some(unit_cost * 2.0));
            assert_eq!(weekly.estimated_limit_usd, None);
            assert!(weekly.estimate_complete);
            assert!(weekly.unknown_models.is_empty());
            assert_breakdown_cost(&weekly, unit_cost * 2.0);
            let models = cycles[0].cycle.model_usage.as_ref().unwrap();
            assert_eq!(models[0].total_tokens, 300);
            assert_eq!(models[0].request_count, Some(3));
            assert_eq!(models[0].cost_usd, Some(unit_cost * 2.0));
            assert_eq!(models[1].request_count, Some(1));
            assert_eq!(models[1].cost_usd, Some(0.0));
            assert!(models.iter().all(|model| model.cost_complete));
            for full in [daily, session] {
                let full = full.build(day(5), "test").last_30_days.unwrap();
                assert_eq!(full.tokens, 400);
                assert_eq!(
                    full.estimated_cost_usd,
                    Some(unit_cost + unit_cost + unit_cost)
                );
                assert!(!full.estimate_complete);
                assert_eq!(full.unknown_models, vec!["unknown-after-exhaustion"]);
            }
            assert_eq!(cycles[0].recovery.baseline_tokens, 400);
        }
    }

    #[test]
    fn persisted_earliest_cutoff_repairs_closed_cycles_and_isolates_accounts_and_new_weeks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.db");
        for credit_mode in [false, true] {
            let storage = Storage::open(&path).unwrap();
            let mut buckets =
                build_cycle_buckets(vec![anchor(1, Some(day(4))), anchor(8, None)], day(9));
            for timestamp in [day(2), day(3), day(5), day(8)] {
                add_cycle_event(
                    &mut buckets,
                    timestamp,
                    "model",
                    100,
                    Some(1.0),
                    "Oh My Pi",
                    false,
                    None,
                );
            }
            let records = build_cycle_history(buckets, day(9), "test");
            let recovery = records[0].recovery.clone();
            persist_cycles(&storage, Some("account-a"), records, credit_mode).unwrap();
            drop(storage);
            let storage = Storage::open(&path).unwrap();
            let persisted = storage
                .load_reset_cycles("codex", "account-a", cycle_storage_key(credit_mode))
                .unwrap();
            assert!(storage
                .load_reset_cycles("codex", "account-b", cycle_storage_key(credit_mode),)
                .unwrap()
                .is_empty());
            assert_eq!(persisted[1].exhausted_at, Some(day(4)));
            // Earlier OMP evidence repairs the stored closed cycle. A later live
            // observation in the same cluster must not replace that evidence.
            let mut buckets = restore_cycle_buckets(
                vec![anchor(1, Some(day(2))), anchor(1, Some(day(6)))],
                &persisted,
                day(10),
            );
            for timestamp in [day(2), day(3), day(5), day(8)] {
                add_cycle_event(
                    &mut buckets,
                    timestamp,
                    "model",
                    100,
                    Some(1.0),
                    "Oh My Pi",
                    false,
                    None,
                );
            }
            let mut rebuilt = build_cycle_history(buckets, day(10), "test");
            assert_eq!(rebuilt[0].exhausted_at, Some(day(2)));
            assert_eq!(rebuilt[0].cycle.ended_at, Some(day(8)));
            assert_eq!(rebuilt[0].recovery, recovery);
            assert_eq!(rebuilt[0].cycle.usage.tokens, 300);
            assert_eq!(rebuilt[0].cycle.usage.estimated_cost_usd, Some(1.0));
            assert_eq!(
                rebuilt[0].cycle.model_usage.as_ref().unwrap()[0].request_count,
                Some(3)
            );
            assert!(rebuilt[0].cycle.usage.estimate_complete);
            assert_eq!(rebuilt[1].exhausted_at, None);
            let weekly =
                current_weekly_period(&mut rebuilt, Some(day(8)), day(10), Some(50.0)).unwrap();
            assert_eq!(weekly.estimated_cost_usd, Some(1.0));
            assert_eq!(weekly.estimated_limit_usd, None);
            persist_cycles(&storage, Some("account-a"), rebuilt, credit_mode).unwrap();
        }
    }

    #[test]
    fn empty_exhausted_week_persists_without_previous_history_and_never_infers_legacy_cutoffs() {
        let quotas = vec![QuotaWindow {
            id: "weekly".into(),
            label: "Weekly".into(),
            used_percent: 100.0,
            resets_at: Some(day(8)),
            period_seconds: 604800,
            format: Default::default(),
            used_value: None,
            limit_value: None,
            unit: None,
            estimated: false,
            source_note: None,
        }];
        let live = current_weekly_anchor(&quotas, day(3)).unwrap();
        assert_eq!(live.exhausted_at, Some(day(3)));
        let mut cycles = build_cycle_history(
            restore_cycle_buckets(vec![live], &[], day(3)),
            day(3),
            "test",
        );
        let weekly = current_weekly_period(&mut cycles, Some(day(1)), day(3), Some(100.0)).unwrap();
        assert_eq!(weekly.tokens, 0);
        assert_eq!(cycles[0].exhausted_at, Some(day(3)));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("usage.db");
        let storage = Storage::open(&path).unwrap();
        persist_cycles(&storage, Some("account"), cycles.clone(), false).unwrap();
        drop(storage);
        let storage = Storage::open(&path).unwrap();
        let loaded = storage
            .load_reset_cycles("codex", "account", cycle_storage_key(false))
            .unwrap();
        let mut buckets = restore_cycle_buckets(Vec::new(), &loaded, day(5));
        add_cycle_event(
            &mut buckets,
            day(4),
            "unknown",
            100,
            None,
            "Codex",
            true,
            None,
        );
        let rebuilt = build_cycle_history(buckets, day(5), "test");
        assert_eq!(rebuilt[0].cycle.usage.estimated_cost_usd, Some(0.0));
        assert!(rebuilt[0].cycle.usage.estimate_complete);
        // A stored 100% ratio and coverage time do not constitute observation evidence.
        cycles[0].exhausted_at = None;
        let mut buckets = restore_cycle_buckets(Vec::new(), &cycles, day(5));
        add_cycle_event(
            &mut buckets,
            day(4),
            "unknown",
            100,
            None,
            "Codex",
            true,
            None,
        );
        let legacy = build_cycle_history(buckets, day(5), "test");
        assert_eq!(legacy[0].exhausted_at, None);
        assert!(!legacy[0].cycle.usage.estimate_complete);
    }

    #[test]
    fn unmatched_history_fallback_never_reintroduces_extra_allowance_cost() {
        let mut cycles = build_cycle_history(
            build_cycle_buckets(vec![anchor(1, Some(day(3)))], day(5)),
            day(5),
            "test",
        );
        cycles[0].cycle.ended_at = Some(day(8));
        let raw = || {
            let mut accumulator = DailyUsageAccumulator::default();
            accumulator.add_variant(
                day(4).with_timezone(&Local).date_naive(),
                100,
                1.0,
                "model",
                "Codex",
                None,
            );
            accumulator
        };
        assert!(current_weekly_period(&mut cycles, Some(day(1)), day(9), Some(100.0),).is_none());
        assert!(
            weekly_fallback_period(raw(), &cycles, Some(day(1)), day(9), "test", Some(100.0),)
                .is_none()
        );
        for records in [&[][..], cycles.as_slice()] {
            let next =
                weekly_fallback_period(raw(), records, Some(day(8)), day(9), "test", Some(50.0))
                    .unwrap();
            assert_eq!(next.tokens, 100);
            assert_eq!(next.estimated_cost_usd, Some(1.0));
        }
        cycles[0].exhausted_at = None;
        assert!(
            weekly_fallback_period(raw(), &cycles, Some(day(1)), day(9), "test", Some(100.0),)
                .is_some()
        );
    }

    #[test]
    fn genuine_missing_or_unknown_subscription_facts_stay_partial() {
        let mut buckets = build_cycle_buckets(vec![anchor(1, Some(day(3)))], day(5));
        add_cycle_event(
            &mut buckets,
            day(2),
            "unknown-before",
            100,
            None,
            "Codex",
            true,
            None,
        );
        add_cycle_event(
            &mut buckets,
            day(4),
            "unknown-after",
            100,
            None,
            "Codex",
            true,
            None,
        );
        let records = build_cycle_history(buckets, day(5), "test");
        assert!(!records[0].cycle.usage.estimate_complete);
        assert_eq!(
            records[0].cycle.usage.unknown_models,
            vec!["unknown-before"]
        );
        let mut buckets = restore_cycle_buckets(Vec::new(), &records, day(6));
        // Only the excluded request is recoverable. Its tokens must still discharge
        // their original coverage, but the missing pre-cutoff request remains unknown.
        add_cycle_event(
            &mut buckets,
            day(4),
            "unknown-after",
            100,
            None,
            "Codex",
            true,
            None,
        );
        let rebuilt = build_cycle_history(buckets, day(6), "test");
        assert_eq!(rebuilt[0].cycle.usage.tokens, 200);
        assert!(!rebuilt[0].cycle.usage.estimate_complete);
        assert_eq!(rebuilt[0].cycle.usage.estimated_limit_usd, None);
        let models = rebuilt[0].cycle.model_usage.as_ref().unwrap();
        assert!(models.iter().any(|model| model.model == "Unattributed"
            && model.total_tokens == 100
            && !model.cost_complete));
    }

    #[test]
    fn deleted_source_and_database_reopen_keep_raw_spend_and_subscription_cutoff() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("codex");
        let source = home.join("sessions/usage.jsonl");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        let mut content = String::from(
            "{\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-6-astra\",\"service_tier\":\"default\"}}\n",
        );
        for timestamp in [day(2), day(4)] {
            content.push_str(&json!({
                "type": "event_msg", "timestamp": timestamp,
                "payload": {"type": "token_count", "info": {
                    "last_token_usage": {"input_tokens": 100, "output_tokens": 0, "total_tokens": 100}
                }}
            }).to_string());
            content.push('\n');
        }
        fs::write(&source, content).unwrap();
        let path = directory.path().join("usage.db");
        for reopen in [false, true] {
            let storage = Storage::open(&path).unwrap();
            let events = scan_codex_events(
                &storage,
                std::slice::from_ref(&home),
                NaiveDate::MIN,
                Some("account"),
            )
            .unwrap();
            assert_eq!(events.len(), 2);
            for credit_mode in [false, true] {
                let mut pricing = crate::pricing::test_bundled_pricing();
                pricing.codex_credit_mode = credit_mode;
                let persisted = storage
                    .load_reset_cycles("codex", "account", cycle_storage_key(credit_mode))
                    .unwrap();
                let anchors = if reopen {
                    Vec::new()
                } else {
                    vec![anchor(1, Some(day(3)))]
                };
                let mut buckets = restore_cycle_buckets(anchors, &persisted, day(5));
                let mut daily = DailyUsageAccumulator::default();
                aggregate_into(
                    &events,
                    day(5),
                    &pricing,
                    &mut daily,
                    None,
                    &mut DailyUsageAccumulator::default(),
                    None,
                    &mut DailyUsageAccumulator::default(),
                    &mut buckets,
                );
                let cycles = build_cycle_history(buckets, day(5), "test");
                let cost = estimate_cost(&events[0], &pricing).unwrap();
                assert_eq!(cycles[0].exhausted_at, Some(day(3)));
                assert_eq!(cycles[0].cycle.usage.tokens, 200);
                assert_eq!(cycles[0].cycle.usage.estimated_cost_usd, Some(cost));
                assert!(cycles[0].cycle.usage.estimate_complete);
                let total = daily.build(day(5), "test").last_30_days.unwrap();
                assert_eq!(total.tokens, 200);
                assert_eq!(total.estimated_cost_usd, Some(cost * 2.0));
                persist_cycles(&storage, Some("account"), cycles, credit_mode).unwrap();
            }
            drop(storage);
            if !reopen {
                fs::remove_file(&source).unwrap();
            }
        }
    }
}

#[cfg(test)]
#[path = "child_session_regressions.rs"]
mod child_session_regressions;
