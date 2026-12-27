use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::{DateTime, Days, Local, NaiveDate, Utc};
use rusqlite::{config::DbConfig, Connection, OpenFlags, OptionalExtension};

use crate::{
    pricing::{ModelPricing, TokenBreakdown},
    providers::{
        codex::{
            local_usage::{estimate_token_cost, model_has_rates},
            observations::{Evidence, STALE_OPEN_MS},
        },
        daily_usage::DailyUsageAccumulator,
    },
    storage::{codex_archive::Replay, Storage},
};

pub(super) mod activity;
mod discovery;
mod history;
mod session;

use super::log_usage::{JournalSummary, LogCacheError};
use discovery::{discover_omp_files, local_directory, local_file_state, LocalFileState};
use session::{
    merge_session_event, normalize_anonymous_occurrences, parse_session_usage, SessionUsageEvent,
};

#[cfg(test)]
use walkdir::WalkDir;

#[cfg(test)]
use session::parse_jsonl;

#[derive(Debug, thiserror::Error)]
pub enum OmpUsageError {
    #[error("Oh My Pi usage database is unavailable")]
    Database,
    #[error("Oh My Pi session files could not be discovered")]
    Discovery,
    #[error(transparent)]
    LogCache(#[from] LogCacheError),
}

const OMP_CACHE_KEY: &str = "omp";
// v29 verifies independent Astra side-call rates and nested prompt clocks.
const SESSION_CACHE_SCHEMA_VERSION: u8 = 29;
pub(super) const OMP_CODEX_IMAGE_MODEL: &str = "gpt-image-2-codex";
#[cfg(test)]
const WEEKLY_WINDOW_SECONDS: i64 = 7 * 24 * 60 * 60;
#[cfg(test)]
const ANCHOR_CLUSTER_SECONDS: i64 = 5 * 60;

#[derive(Debug, Default)]
#[cfg(test)]
pub struct OmpScanOutcome {
    pub included: bool,
    pub events: Vec<PricedOmpEvent>,
    pub weekly_anchors: Vec<QuotaCycleAnchor>,
}

#[derive(Debug, Clone)]
#[cfg(test)]
pub struct PricedOmpEvent {
    pub timestamp: DateTime<Utc>,
    pub model: String,
    pub total: u64,
    pub cost: Option<f64>,
    pub cache_usage: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
pub struct QuotaCycleAnchor {
    pub started_at: DateTime<Utc>,
    pub scheduled_reset_at: DateTime<Utc>,
    pub used_percent: f64,
    pub exhausted_at: Option<DateTime<Utc>>,
}

#[cfg(test)]
pub(super) struct SessionSource<'a> {
    pub directory: &'a Path,
    pub cache_key: &'a str,
    pub identity_key: &'a str,
    pub label: &'a str,
    /// Empty means all models. Otherwise compare only explicitly known pricing aliases.
    pub allowed_models: &'a [&'a str],
}

#[derive(Default)]
pub(super) struct OmpUsage {
    events: Vec<SessionUsageEvent>,
    pub evidence: Evidence,
    pub replay_from: Option<DateTime<Utc>>,
    pub owner: Option<String>,
    #[cfg(test)]
    pub weekly_anchors: Vec<QuotaCycleAnchor>,
}

impl OmpUsage {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn aggregate_into(
        &self,
        now: DateTime<Utc>,
        pricing: &ModelPricing,
        session_start: Option<DateTime<Utc>>,
        weekly_start: Option<DateTime<Utc>>,
        accumulator: &mut DailyUsageAccumulator,
        session_accumulator: &mut DailyUsageAccumulator,
        weekly_accumulator: &mut DailyUsageAccumulator,
        add_cycle_event: impl FnMut(DateTime<Utc>, &str, u64, Option<f64>, bool, Option<(u64, u64)>),
    ) -> bool {
        aggregate_session_events(
            &self.events,
            "Oh My Pi",
            now,
            pricing,
            session_start,
            weekly_start,
            accumulator,
            session_accumulator,
            weekly_accumulator,
            add_cycle_event,
        )
    }
}

pub(super) fn retain(
    storage: &Storage,
    now: DateTime<Utc>,
    expected_account_id: Option<&str>,
    since_ms: Option<i64>,
    replay: &Replay<'_>,
) -> Result<OmpUsage, OmpUsageError> {
    retain_home(
        storage,
        &omp_home(),
        now,
        expected_account_id,
        Some((since_ms, replay)),
    )
}

pub(super) fn retain_home(
    storage: &Storage,
    home: &Path,
    now: DateTime<Utc>,
    expected_account_id: Option<&str>,
    request: Option<(Option<i64>, &Replay<'_>)>,
) -> Result<OmpUsage, OmpUsageError> {
    let identity_key =
        crate::hashing::sha256_hex(expected_account_id.unwrap_or_default().as_bytes());
    let since_ms = request.and_then(|(cursor, _)| cursor);
    let Some(mut evidence) = read_profile(home, expected_account_id, now, since_ms)? else {
        let mut usage = OmpUsage::default();
        if expected_account_id.is_some_and(|id| !id.trim().is_empty())
            && discovery::missing_directory(&home.join("agent"))
                .map_err(|_| OmpUsageError::Discovery)?
            && !storage
                .has_omp_images(&identity_key)
                .map_err(LogCacheError::from)?
            && !storage
                .has_usage_events(OMP_CACHE_KEY, &identity_key, 1)
                .map_err(LogCacheError::from)?
        {
            storage
                .sync_omp_open(&identity_key, None)
                .map_err(LogCacheError::from)?;
            usage.evidence.complete = true;
            if let Some((_, replay)) = request {
                usage.owner = Some(identity_key);
                usage.replay_from = storage
                    .archive_cutoff(replay.id, replay.pricing, now)
                    .map_err(LogCacheError::from)?;
            }
            return Ok(usage);
        }
        crate::app_warn!(
            "plugin:omp",
            "Oh My Pi Codex usage skipped because its OAuth account could not be matched to Codex"
        );
        return Ok(usage);
    };

    let discovered = discover_omp_files(home, &[]).map_err(|_| OmpUsageError::Discovery)?;
    let discovery_complete = discovered.is_complete();
    if !discovery_complete {
        crate::app_warn!(
            "plugin:omp",
            "An Oh My Pi session could not be verified; cached sessions will not be pruned"
        );
    }
    let complete = retain_session_events(
        storage,
        OMP_CACHE_KEY,
        &identity_key,
        discovered.paths(),
        |path| discovered.open(path),
        |path| discovered.accepts_legacy_path(path),
        |path| discovered.damage_start(path),
        discovery_complete,
        now,
        &mut evidence,
        |_| true,
    )?;
    evidence.complete &= complete;
    // Pending turns have no ledger row. Reconcile their open-ended union
    // before looking up the archive, including when the last one disappears.
    let earliest = evidence
        .activity
        .iter()
        .filter_map(|&(start, end)| (end == i64::MAX).then_some(start))
        .min();
    storage
        .sync_omp_open(&identity_key, earliest)
        .map_err(LogCacheError::from)?;
    let (events, replay_from) = storage
        .omp_replay(
            &identity_key,
            now,
            request.map(|(_, r)| r),
            &evidence.points,
            &evidence.conflicts,
        )
        .map_err(LogCacheError::from)?;
    // Ingestion can itself invalidate an archive. Use the actual text replay
    // boundary, not the previously saved checkpoint, for image vetoes too.
    storage
        .load_omp_images(&identity_key, replay_from, &mut evidence.activity)
        .map_err(LogCacheError::from)?;
    Ok(OmpUsage {
        replay_from,
        owner: Some(identity_key),
        events: select_session_events(events, now, true, &mut evidence),
        #[cfg(test)]
        weekly_anchors: weekly_anchors(&evidence.points),
        evidence,
    })
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn scan_home_into(
    storage: &Storage,
    home: &Path,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    expected_account_id: Option<&str>,
    session_start: Option<DateTime<Utc>>,
    weekly_start: Option<DateTime<Utc>>,
    accumulator: &mut DailyUsageAccumulator,
    session_accumulator: &mut DailyUsageAccumulator,
    weekly_accumulator: &mut DailyUsageAccumulator,
) -> Result<OmpScanOutcome, OmpUsageError> {
    let usage = retain_home(storage, home, now, expected_account_id, None)?;
    let mut outcome = collect_priced_events(
        &usage.events,
        "Oh My Pi",
        now,
        pricing,
        session_start,
        weekly_start,
        accumulator,
        session_accumulator,
        weekly_accumulator,
    );
    outcome.weekly_anchors = usage.weekly_anchors;
    Ok(outcome)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn scan_sessions_into(
    storage: &Storage,
    source: SessionSource<'_>,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    session_start: Option<DateTime<Utc>>,
    weekly_start: Option<DateTime<Utc>>,
    accumulator: &mut DailyUsageAccumulator,
    session_accumulator: &mut DailyUsageAccumulator,
    weekly_accumulator: &mut DailyUsageAccumulator,
) -> Result<OmpScanOutcome, LogCacheError> {
    let directory =
        fs::canonicalize(source.directory).unwrap_or_else(|_| source.directory.to_path_buf());
    let paths = discover_files(&directory);
    let mut evidence = Evidence::default();
    retain_session_events(
        storage,
        source.cache_key,
        source.identity_key,
        &paths,
        |path| {
            #[cfg(test)]
            if source.cache_key == OMP_CACHE_KEY {
                return match local_file_state(path)? {
                    LocalFileState::Present(file) => Ok(Some(file)),
                    LocalFileState::Missing => Ok(None),
                    LocalFileState::Rejected => Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid local log path",
                    )),
                };
            }
            // Recovery can visit an old path that is no longer a regular log.
            // Do not block by opening a FIFO or device in the independent source.
            match fs::metadata(path) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "local log path is not a regular file",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            }
            match fs::File::open(path) {
                Ok(file) => Ok(Some(file)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        },
        |path| path.starts_with(&directory) || path.starts_with(source.directory),
        |_| None,
        true,
        now,
        &mut evidence,
        |event| {
            source.allowed_models.is_empty()
                || source
                    .allowed_models
                    .contains(&pricing.display_family(&event.model).as_str())
        },
    )?;
    let events = select_session_events(
        storage.load_usage_events(source.cache_key, source.identity_key, 1)?,
        now,
        source.cache_key == OMP_CACHE_KEY,
        &mut evidence,
    );
    Ok(collect_priced_events(
        &events,
        source.label,
        now,
        pricing,
        session_start,
        weekly_start,
        accumulator,
        session_accumulator,
        weekly_accumulator,
    ))
}

// Same-snapshot collision detection must use exactly the identity that
// the journal will merge. Anonymous calls use their own occurrence ordinal.
#[derive(PartialEq, Eq, Hash)]
enum RequestKey<'a> {
    Response(&'a str),
    Entry(&'a str, DateTime<Utc>, &'a str),
}

fn request_key<'a>(
    response: Option<&'a str>,
    entry: Option<&'a str>,
    timestamp: DateTime<Utc>,
    model: &'a str,
) -> Option<RequestKey<'a>> {
    if let Some(id) = response.filter(|id| !id.is_empty()) {
        Some(RequestKey::Response(id))
    } else {
        entry
            .filter(|id| !id.is_empty())
            .map(|id| RequestKey::Entry(id, timestamp, model))
    }
}

fn session_key(
    response: Option<&str>,
    entry: Option<&str>,
    session: Option<&str>,
    timestamp: DateTime<Utc>,
    model: &str,
    occurrence: u64,
) -> Result<String, serde_json::Error> {
    use super::log_usage::usage_event_key;
    match request_key(response, entry, timestamp, model) {
        Some(RequestKey::Response(id)) => usage_event_key(&("response", id)),
        Some(RequestKey::Entry(id, time, model)) => usage_event_key(&("entry", id, time, model)),
        // The first anonymous occurrence retains its original account key.
        None if occurrence <= 1 => usage_event_key(&(session, timestamp, model)),
        None => usage_event_key(&(session, timestamp, model, occurrence)),
    }
}

fn event_key(event: &SessionUsageEvent) -> Result<String, serde_json::Error> {
    session_key(
        event.response_id.as_deref(),
        event.id.as_deref(),
        event.session_id.as_deref(),
        event.timestamp,
        &event.model,
        event.anonymous_occurrence,
    )
}

impl JournalSummary {
    fn replay(
        self,
        path: &Path,
        now: DateTime<Utc>,
        evidence: &mut Evidence,
        companions: &mut HashMap<PathBuf, Vec<(i64, i64)>>,
        damage_start: impl FnOnce() -> Option<i64>,
    ) {
        // Only the second stable observation can localize damage to an
        // inactive file. Neither a restored mtime nor a new append suffices.
        let now = now.timestamp_millis();
        let last = self.latest_ms.max(self.modified_ms);
        // Sorted path components put stem/child.jsonl before stem.jsonl.
        // Only a stable hit for that exact main in this scan can attest
        // its header. A miss, read failure or replacement cannot do so.
        if let Some(intervals) = companions.remove(path) {
            if self.cache_hit
                && self.clock_matches
                && !self.unverified_clock
                && now.saturating_sub(last) > STALE_OPEN_MS
                && intervals
                    .iter()
                    .all(|&(start, _)| start <= self.modified_ms)
            {
                evidence.conflicts.extend(intervals);
            } else {
                evidence.complete = false;
            }
        }
        let historical_damage = self.incomplete
            && self.cache_hit
            && !self.unverified_clock
            && self.modified_ms > 0
            && now.saturating_sub(last) > STALE_OPEN_MS;
        let session_start = if historical_damage
            && self.clock_matches
            && self.earliest_ms == 0
            && self.latest_ms == 0
        {
            damage_start().filter(|&at| at <= self.modified_ms)
        } else {
            None
        };
        let damage = session_start.or_else(|| {
            (historical_damage && self.earliest_ms > 0 && self.earliest_ms <= self.latest_ms)
                .then_some(self.earliest_ms)
        });
        if let Some(start) = damage {
            let main = session_start.and_then(|_| {
                let directory = path.parent()?;
                discovery::session_clock(directory.file_name()?.to_str()?)?;
                Some(directory.with_extension("jsonl"))
            });
            if let Some(main) = main {
                companions.entry(main).or_default().push((start, last));
            } else {
                evidence.conflicts.push((start, last));
            }
        }
        // Keep the existing longer archive horizon for healthy journals.
        const WINDOW: i64 = 604_800_000 + 600_000;
        let archived = !self.incomplete && last > 0 && now.saturating_sub(last) > 2 * WINDOW;
        if !archived && damage.is_none() {
            evidence.complete &= !self.incomplete;
            evidence.links.extend(self.links);
        }
        for (start, end) in self.activity {
            if (archived || damage.is_some()) && end == i64::MAX && start <= last {
                evidence.activity.push((start, last));
            } else {
                evidence.activity.push((start, end));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn retain_session_events(
    storage: &Storage,
    cache_key: &str,
    identity_key: &str,
    paths: &[PathBuf],
    opener: impl Fn(&Path) -> io::Result<Option<fs::File>> + Sync,
    accepts_legacy_path: impl Fn(&Path) -> bool + Sync,
    damage_start: impl Fn(&Path) -> Option<i64>,
    discovery_complete: bool,
    now: DateTime<Utc>,
    evidence: &mut Evidence,
    include: impl Fn(&SessionUsageEvent) -> bool,
) -> Result<bool, LogCacheError> {
    let exclude_image_usage = cache_key == OMP_CACHE_KEY;
    let mut companions = HashMap::new();
    let complete = super::log_usage::retain_log_usage_with_normalization(
        storage,
        cache_key,
        identity_key,
        "codex",
        SESSION_CACHE_SCHEMA_VERSION,
        |_, _| false,
        1,
        paths,
        opener,
        accepts_legacy_path,
        exclude_image_usage,
        discovery_complete,
        |path, content| {
            let mut images = Vec::new();
            let (events, mut summary) = parse_session_usage(
                content,
                exclude_image_usage.then_some(&mut images),
                Some(path),
            )?;
            summary.images = images;
            Ok((events, summary))
        },
        |path, summary| summary.replay(path, now, evidence, &mut companions, || damage_start(path)),
        |path, events| {
            // Recovered legacy caches may still contain image calls.
            if exclude_image_usage && events.iter().any(SessionUsageEvent::is_image_usage) {
                let mut images = Vec::new();
                for event in events.iter().filter(|event| event.is_image_usage()) {
                    let end = event.timestamp.timestamp_millis();
                    images.push((event_key(event)?, event.started_ms.unwrap_or(end), end));
                }
                storage.record_omp_images(identity_key, &images)?;
                events.retain(|event| !event.is_image_usage());
            }
            normalize_anonymous_occurrences(events);
            session::stamp_sources(path, events);
            Ok(())
        },
        event_key,
        include,
        Some(merge_session_event),
    )?;
    Ok(complete && companions.is_empty())
}

fn record_conflict(event: &SessionUsageEvent, now: DateTime<Utc>, evidence: &mut Evidence) {
    let (start, end) = event.interval();
    if event.time_unverified || start <= 0 || end < start || end > now.timestamp_millis() {
        evidence.complete = false;
    } else {
        evidence.conflicts.push((start, end));
    }
}

fn select_session_events(
    mut events: Vec<SessionUsageEvent>,
    now: DateTime<Utc>,
    exclude_image_usage: bool,
    evidence: &mut Evidence,
) -> Vec<SessionUsageEvent> {
    // Previously journaled images still veto silence. Keep them out of text
    // request deduplication, since an image cannot displace a metered call.
    if exclude_image_usage {
        let known = evidence.activity.len();
        events.retain(|event| {
            if !event.is_image_usage() {
                return true;
            }
            let range = event.interval();
            if !evidence.activity[..known].contains(&range) {
                evidence.activity.push(range);
            }
            if event.has_dedup_conflict() {
                record_conflict(event, now, evidence);
            }
            false
        });
        evidence.complete &= evidence.activity.iter().all(|&(start, end)| {
            start > 0
                && start <= now.timestamp_millis()
                && start <= end
                && (end == i64::MAX || end <= now.timestamp_millis())
        });
    }
    // The archive index already orders the suffix by second and event key.
    // Only sort within those seconds, preserving stable ties. A full replay
    // or a legacy cache still needs the ordinary chronological sort.
    let order = |event: &SessionUsageEvent| (event.timestamp, !event.has_tokens());
    if events.is_sorted_by_key(|event| event.timestamp.timestamp()) {
        for second in events.chunk_by_mut(|a, b| a.timestamp.timestamp() == b.timestamp.timestamp())
        {
            second.sort_by_key(order);
        }
    } else {
        events.sort_by_key(order);
    }
    evidence.activity.reserve(events.len());
    // References keep the response identifiers out of an extra allocation per event.
    let mut seen_ids = HashMap::new();
    let mut seen_responses = HashMap::with_capacity(events.len());
    let mut duplicates = Vec::new();
    for (index, event) in events.iter().enumerate() {
        let (start, end) = event.interval();
        if event.timestamp > now
            || event.time_unverified
            || start <= 0
            || start > end
            || end > now.timestamp_millis()
            || (event.id.is_none() && event.response_id.is_none() && event.session_id.is_none())
        {
            evidence.complete = false;
        }
        // Entry IDs are only eight hex characters. A fork inherits the timestamp and
        // model too, while an unrelated request may legitimately reuse the short ID.
        if index != 0 && events[index - 1].timestamp != event.timestamp {
            seen_ids.clear();
        }
        let id = event.id.as_deref().map(|id| (id, event.model.as_str()));
        let response = event.response_id.as_deref();
        let prior = id
            .and_then(|key| seen_ids.get(&key).copied())
            .or_else(|| response.and_then(|key| seen_responses.get(key).copied()));
        let primary = prior.unwrap_or(index);
        if let Some(key) = id {
            seen_ids.insert(key, primary);
        }
        if let Some(key) = response {
            seen_responses.insert(key, primary);
        }
        if prior.is_some() {
            duplicates.push((index, primary));
        }
    }
    if !duplicates.is_empty() {
        for &(index, primary) in &duplicates {
            let (head, tail) = events.split_at_mut(index);
            tail[0].multiple_sources = true;
            tail[0].dedup_conflict = true;
            head[primary] = merge_session_event(&head[primary], &tail[0]);
        }
        let mut duplicates = duplicates.into_iter().peekable();
        let mut index = 0;
        events.retain(|_| {
            let keep = duplicates
                .next_if(|&(duplicate, _)| duplicate == index)
                .is_none();
            index += 1;
            keep
        });
    }
    for event in &mut events {
        let (start, end) = event.interval();
        evidence.activity.push((start, end));
        if event.has_dedup_conflict() {
            record_conflict(event, now, evidence);
        } else if event.inherited_from_fork == Some(false) && start < end {
            if let Some(link) = event.request_link.take() {
                // A reply can start before the prompt is flushed. Its metered
                // span still covers the earlier start; repair only the exact
                // open interval that was observed for this prompt.
                let request_start = event.request_started_ms.unwrap_or(start);
                if request_start != start {
                    evidence.activity.push((request_start, end));
                }
                evidence.links.push((request_start, end, link));
                for (queued, digest) in event.queued_links.drain(..) {
                    evidence.activity.push((queued, end));
                    evidence.links.push((queued, end, digest));
                }
            }
        }
    }
    // Genuine zero-token cancellations are activity only. An unreadable
    // amount is not a cancellation, even when no numeric bucket survived.
    events.retain(|event| {
        event.timestamp <= now
            && (event.has_tokens()
                || event.has_pricing_conflict()
                || (!event.is_memory() && !event.has_complete_usage()))
    });
    for event in &mut events {
        event.recover_retained_speed();
    }
    events
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn collect_priced_events(
    events: &[SessionUsageEvent],
    label: &str,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    session_start: Option<DateTime<Utc>>,
    weekly_start: Option<DateTime<Utc>>,
    accumulator: &mut DailyUsageAccumulator,
    session_accumulator: &mut DailyUsageAccumulator,
    weekly_accumulator: &mut DailyUsageAccumulator,
) -> OmpScanOutcome {
    let mut priced = Vec::with_capacity(events.len());
    let included = aggregate_session_events(
        events,
        label,
        now,
        pricing,
        session_start,
        weekly_start,
        accumulator,
        session_accumulator,
        weekly_accumulator,
        |timestamp, model, total, cost, _, cache_usage| {
            priced.push(PricedOmpEvent {
                timestamp,
                model: model.to_owned(),
                total,
                cost,
                cache_usage,
            });
        },
    );
    OmpScanOutcome {
        included,
        events: priced,
        weekly_anchors: Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn aggregate_session_events(
    events: &[SessionUsageEvent],
    label: &str,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    session_start: Option<DateTime<Utc>>,
    weekly_start: Option<DateTime<Utc>>,
    accumulator: &mut DailyUsageAccumulator,
    session_accumulator: &mut DailyUsageAccumulator,
    weekly_accumulator: &mut DailyUsageAccumulator,
    mut add_cycle_event: impl FnMut(DateTime<Utc>, &str, u64, Option<f64>, bool, Option<(u64, u64)>),
) -> bool {
    let since_date = now
        .with_timezone(&Local)
        .date_naive()
        .checked_sub_days(Days::new(29))
        .unwrap_or(NaiveDate::MIN);
    for event in events {
        let cost = if event.has_pricing_conflict() {
            None
        } else if event.is_memory() {
            // Exclude memory from display estimates, not from retained usage or requests.
            Some(0.0)
        } else {
            event
                .speed
                .filter(|_| !event.needs_astra_source() && event.has_complete_usage())
                .and_then(|speed| {
                    estimate_token_cost(
                        &event.timestamp,
                        &event.model,
                        TokenBreakdown {
                            input: event.input,
                            output: event.output,
                            cache_read: event.cache_read,
                            cache_write_5m: event
                                .cache_write
                                .saturating_sub(event.cache_write_1h)
                                .saturating_sub(event.cache_write_12h),
                            cache_write_1h: event.cache_write_1h,
                            cache_write_12h: event.cache_write_12h,
                            speed,
                        },
                        pricing,
                    )
                })
        };
        let unknown_model =
            cost.is_none() && !model_has_rates(&event.timestamp, &event.model, pricing);
        add_cycle_event(
            event.timestamp,
            &event.model,
            event.total,
            cost,
            unknown_model,
            event.cache_usage,
        );
        let date = event.timestamp.with_timezone(&Local).date_naive();
        let Some(cost) = cost else {
            let add_unpriced = |accumulator: &mut DailyUsageAccumulator| {
                if event.total == 0 {
                    accumulator.mark_incomplete(date);
                } else {
                    accumulator.add_unpriced_variant(
                        date,
                        event.total,
                        &event.model,
                        label,
                        event.cache_usage,
                    );
                }
                if unknown_model {
                    accumulator.add_unknown_model(date, &event.model);
                }
            };
            if date >= since_date {
                add_unpriced(accumulator);
            }
            if session_start.is_some_and(|start| event.timestamp >= start) {
                add_unpriced(session_accumulator);
            }
            if weekly_start.is_some_and(|start| event.timestamp >= start) {
                add_unpriced(weekly_accumulator);
            }
            continue;
        };
        if date >= since_date {
            add_event(accumulator, date, event, cost, label);
        }
        if session_start.is_some_and(|start| event.timestamp >= start) {
            add_event(session_accumulator, date, event, cost, label);
        }
        if weekly_start.is_some_and(|start| event.timestamp >= start) {
            add_event(weekly_accumulator, date, event, cost, label);
        }
    }

    !events.is_empty()
}

#[cfg(test)]
fn weekly_anchors(
    points: &[crate::providers::codex::observations::Point],
) -> Vec<QuotaCycleAnchor> {
    let mut clustered: Vec<(i64, f64, Option<DateTime<Utc>>)> = Vec::new();
    let mut previous = None;
    for point in points {
        let reset_ms = point.reset_ms;
        let recorded_ms = point.at_ms;
        let used_fraction = point.percent / 100.0;
        // A drop from exhaustion starts a new generation even if the new
        // scheduled reset falls within the old compatibility jitter bucket.
        let restarted = previous == Some(100.0) && point.percent < 100.0;
        previous = Some(point.percent);
        let exhausted_at = (used_fraction >= 1.0)
            .then(|| DateTime::from_timestamp_millis(recorded_ms))
            .flatten();
        if let Some((cluster_reset, cluster_used, cluster_exhausted)) = clustered.last_mut() {
            if !restarted
                && reset_ms.abs_diff(*cluster_reset) <= (ANCHOR_CLUSTER_SECONDS * 1000) as u64
            {
                *cluster_reset = (*cluster_reset).min(reset_ms);
                *cluster_used = cluster_used.max(used_fraction);
                *cluster_exhausted = (*cluster_exhausted).into_iter().chain(exhausted_at).min();
                continue;
            }
        }
        clustered.push((reset_ms, used_fraction, exhausted_at));
    }

    clustered
        .into_iter()
        .filter(|(_, used_fraction, _)| *used_fraction > 0.0)
        .filter_map(|(reset_ms, used_fraction, exhausted_at)| {
            let scheduled_reset_at = DateTime::from_timestamp_millis(reset_ms)?;
            let started_at = scheduled_reset_at
                .checked_sub_signed(chrono::Duration::seconds(WEEKLY_WINDOW_SECONDS))?;
            Some(QuotaCycleAnchor {
                started_at,
                scheduled_reset_at,
                used_percent: (used_fraction * 100.0).clamp(0.0, 100.0),
                exhausted_at,
            })
        })
        .collect()
}

fn add_event(
    accumulator: &mut DailyUsageAccumulator,
    date: NaiveDate,
    event: &SessionUsageEvent,
    cost: f64,
    source: &str,
) {
    accumulator.add_variant(
        date,
        event.total,
        cost,
        event.model.trim(),
        source,
        event.cache_usage,
    );
}

#[cfg(test)]
fn discover_files(directory: &Path) -> Vec<PathBuf> {
    let mut paths = WalkDir::new(directory)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
        })
        .map(|entry| entry.into_path())
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    paths
}

fn read_profile(
    home: &Path,
    expected_account_id: Option<&str>,
    now: DateTime<Utc>,
    since_ms: Option<i64>,
) -> Result<Option<Evidence>, OmpUsageError> {
    let Some(account_id) = expected_account_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let Some(mut connection) = open_profile_db(home)? else {
        return Ok(None);
    };
    // Keep the account check and anchor reads in the same SQLite read snapshot.
    let transaction = connection
        .transaction()
        .map_err(|_| OmpUsageError::Database)?;
    if !same_codex_account(&transaction, account_id)? {
        return Ok(None);
    }
    match history::read(&transaction, account_id, now, since_ms) {
        Ok(anchors) => {
            transaction.commit().map_err(|_| OmpUsageError::Database)?;
            Ok(Some(anchors))
        }
        Err(_) => {
            crate::app_warn!("plugin:omp", "Oh My Pi weekly usage history is unavailable");
            Ok(Some(Evidence::default()))
        }
    }
}

fn same_codex_account(connection: &Connection, expected: &str) -> Result<bool, OmpUsageError> {
    connection
        .query_row(
            "SELECT CASE WHEN typeof(data) = 'text' AND json_valid(data) THEN
                       CASE WHEN json_type(data, '$.accountId') = 'text'
                            THEN json_extract(data, '$.accountId') = ?1
                            ELSE 0 END
                    ELSE 0 END
             FROM main.auth_credentials
             WHERE provider = 'openai-codex' AND credential_type = 'oauth'
               AND disabled_cause IS NULL
             ORDER BY updated_at DESC LIMIT 1",
            [expected],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .map(|matched| matched.unwrap_or(false))
        .map_err(|_| OmpUsageError::Database)
}

fn open_profile_db(home: &Path) -> Result<Option<Connection>, OmpUsageError> {
    let Some(agent) = local_directory(&home.join("agent")).map_err(|_| OmpUsageError::Database)?
    else {
        return Ok(None);
    };
    let path = agent.join("agent.db");
    match local_file_state(&path).map_err(|_| OmpUsageError::Database)? {
        LocalFileState::Missing => return Ok(None),
        LocalFileState::Rejected => return Err(OmpUsageError::Database),
        LocalFileState::Present(_) => {}
    }
    // SQLite opens the paths itself, and its Windows VFS may not honor NOFOLLOW.
    // This rejects static redirects but is not atomic with SQLite's later opens.
    for name in ["agent.db-wal", "agent.db-shm", "agent.db-journal"] {
        match local_file_state(&agent.join(name)).map_err(|_| OmpUsageError::Database)? {
            LocalFileState::Missing | LocalFileState::Present(_) => {}
            LocalFileState::Rejected => return Err(OmpUsageError::Database),
        }
    }
    let connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| OmpUsageError::Database)?;
    connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
        .map_err(|_| OmpUsageError::Database)?;
    connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)
        .map_err(|_| OmpUsageError::Database)?;
    connection
        .busy_timeout(Duration::from_millis(750))
        .map_err(|_| OmpUsageError::Database)?;
    Ok(Some(connection))
}

fn omp_home() -> PathBuf {
    std::env::var_os("OMP_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_directory().join(".omp"))
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    mod evidence;
    mod regression;

    use std::{collections::HashMap, fs};

    use chrono::{TimeZone, Utc};
    use rusqlite::Connection;
    #[cfg(not(target_os = "macos"))]
    use tempfile::tempdir;

    #[cfg(target_os = "macos")]
    fn tempdir() -> std::io::Result<tempfile::TempDir> {
        // The system temp directory may be under /var, a symlink to /private/var.
        tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)
    }

    use super::{
        parse_jsonl, read_profile, scan_home_into, scan_sessions_into, weekly_anchors,
        OmpScanOutcome, SessionSource,
    };
    use crate::{
        pricing::{ModelPricing, ModelRates, PricingCatalog, PricingSupplement},
        providers::daily_usage::DailyUsageAccumulator,
        storage::Storage,
    };

    fn create_databases(home: &std::path::Path, account: &str) {
        fs::create_dir_all(home.join("agent")).unwrap();
        let auth = Connection::open(home.join("agent").join("agent.db")).unwrap();
        auth.execute_batch(
            "CREATE TABLE auth_credentials (provider TEXT, credential_type TEXT, data TEXT, \
             disabled_cause TEXT, updated_at INTEGER);
             CREATE TABLE usage_history (
               recorded_at INTEGER,
               provider TEXT,
               account_id TEXT,
               label TEXT,
               used_fraction REAL,
               resets_at INTEGER
             );",
        )
        .unwrap();
        auth.execute(
            "INSERT INTO auth_credentials VALUES ('openai-codex', 'oauth', ?1, NULL, 1)",
            [serde_json::json!({"accountId": account}).to_string()],
        )
        .unwrap();
        auth.execute(
            "INSERT INTO usage_history VALUES (
               1783864800000, 'openai-codex', ?1, '7 days', 0.2, 1784469600000
             )",
            [account],
        )
        .unwrap();

        write_session(
            home,
            "parent.jsonl",
            &[message("abc01234", "2026-07-12T14:00:00Z")],
        );
    }

    #[test]
    fn oauth_account_must_match_without_exposing_credentials() {
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let now = Utc.with_ymd_and_hms(2026, 7, 12, 14, 0, 0).unwrap();
        assert!(read_profile(directory.path(), Some("account-a"), now, None)
            .unwrap()
            .is_some());
        assert!(read_profile(directory.path(), Some("account-b"), now, None)
            .unwrap()
            .is_none());
        assert!(read_profile(directory.path(), None, now, None)
            .unwrap()
            .is_none());
    }

    #[test]
    fn weekly_history_uses_server_reset_anchors() {
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let now = Utc.with_ymd_and_hms(2026, 7, 12, 14, 0, 0).unwrap();
        let evidence = read_profile(directory.path(), Some("account-a"), now, None)
            .unwrap()
            .unwrap();
        let anchors = weekly_anchors(&evidence.points);
        assert_eq!(anchors.len(), 1);
        assert_eq!(anchors[0].used_percent, 20.0);
        assert_eq!(anchors[0].exhausted_at, None);
        assert_eq!(
            anchors[0].scheduled_reset_at.timestamp_millis(),
            1784469600000
        );
        assert_eq!(
            anchors[0].started_at,
            anchors[0].scheduled_reset_at - chrono::Duration::days(7)
        );
    }

    #[test]
    fn weekly_exhaustion_uses_earliest_matching_millisecond_observation_in_reset_cluster() {
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let path = directory.path().join("agent/agent.db");
        let connection = Connection::open(&path).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
        let earliest = now - chrono::Duration::hours(1) + chrono::Duration::milliseconds(123);
        let reset = 1784469600000_i64;
        for (account, recorded, used, reset_ms) in [
            (
                "account-a",
                earliest + chrono::Duration::minutes(10),
                1.1,
                reset,
            ),
            ("account-a", earliest, 1.0, reset + 120_000),
            (
                "account-a",
                earliest - chrono::Duration::minutes(1),
                0.99,
                reset,
            ),
            (
                "account-b",
                earliest - chrono::Duration::minutes(2),
                1.0,
                reset,
            ),
            ("account-a", now + chrono::Duration::seconds(1), 1.0, reset),
            ("account-a", now, 0.25, reset + 604_800_000),
        ] {
            connection
                .execute(
                    "INSERT INTO usage_history VALUES (?1, 'openai-codex', ?2, '7 days', ?3, ?4)",
                    rusqlite::params![recorded.timestamp_millis(), account, used, reset_ms],
                )
                .unwrap();
        }
        let anchors = weekly_anchors(
            &super::history::read(&connection, "account-a", now, None)
                .unwrap()
                .points,
        );
        assert_eq!(anchors.len(), 2);
        assert_eq!(anchors[0].scheduled_reset_at.timestamp_millis(), reset);
        assert_eq!(anchors[0].used_percent, 100.0);
        assert_eq!(anchors[0].exhausted_at, Some(earliest));
        assert_eq!(anchors[1].exhausted_at, None);
        assert_eq!(anchors[1].used_percent, 25.0);
        let other = weekly_anchors(
            &super::history::read(&connection, "account-b", now, None)
                .unwrap()
                .points,
        );
        assert_eq!(other.len(), 1);
        assert_eq!(
            other[0].exhausted_at,
            Some(earliest - chrono::Duration::minutes(2))
        );
    }

    fn message(id: &str, timestamp: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "message", "id": id, "timestamp": timestamp,
            "message": {
                "role": "assistant", "provider": "openai-codex", "model": "gpt-test",
                "serviceTier": "default",
                "usage": {
                    "input": 100, "output": 20, "cacheRead": 50, "cacheWrite": 10,
                    "totalTokens": 180, "cost": {"total": 0}
                }
            }
        })
    }

    fn write_session(home: &std::path::Path, name: &str, messages: &[serde_json::Value]) {
        let path = home.join("agent").join("sessions").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut content = String::from("{\"type\":\"session\",\"id\":\"session\"}\n");
        for message in messages {
            content.push_str(&message.to_string());
            content.push('\n');
        }
        fs::write(path, content).unwrap();
    }

    fn scan(storage: &Storage, home: &std::path::Path, account: &str) -> OmpScanOutcome {
        let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
        let pricing = ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("gpt-test".into(), ModelRates::new(4.0, 20.0))]),
                ..PricingCatalog::default()
            },
            PricingCatalog::default(),
        );
        scan_home_into(
            storage,
            home,
            now,
            &pricing,
            Some(account),
            None,
            None,
            &mut DailyUsageAccumulator::default(),
            &mut DailyUsageAccumulator::default(),
            &mut DailyUsageAccumulator::default(),
        )
        .unwrap()
    }

    #[test]
    fn retained_omp_usage_stays_with_its_matching_oauth_account() {
        use std::io::Write;
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
        assert_eq!(
            scan(&storage, directory.path(), "account-a")
                .events
                .iter()
                .map(|event| event.total)
                .sum::<u64>(),
            180
        );
        let auth = Connection::open(directory.path().join("agent/agent.db")).unwrap();
        let change_account = |account| {
            auth.execute(
                "UPDATE auth_credentials SET data = ?1 WHERE provider = 'openai-codex'",
                [serde_json::json!({"accountId": account}).to_string()],
            )
            .unwrap()
        };
        change_account("account-b");
        assert!(!scan(&storage, directory.path(), "account-a").included);
        assert!(!scan(&storage, directory.path(), "account-b").included);
        let path = directory.path().join("agent/sessions/parent.jsonl");
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{}", message("new-b", "2026-07-12T14:02:00Z")).unwrap();
        drop(file);
        assert_eq!(
            scan(&storage, directory.path(), "account-b")
                .events
                .iter()
                .map(|event| event.total)
                .sum::<u64>(),
            180
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(
            scan(&storage, directory.path(), "account-b")
                .events
                .iter()
                .map(|event| event.total)
                .sum::<u64>(),
            180
        );
        change_account("account-a");
        assert_eq!(
            scan(&storage, directory.path(), "account-a")
                .events
                .iter()
                .map(|event| event.total)
                .sum::<u64>(),
            180
        );
    }

    #[test]
    fn session_append_refreshes_cached_usage_without_stats_database() {
        use std::io::Write;
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        assert!(!directory.path().join("stats.db").exists());
        let initial = scan(&storage, directory.path(), "account-a");
        assert_eq!(
            initial.events.iter().map(|event| event.total).sum::<u64>(),
            180
        );
        assert!(initial.events[0].cost.is_some_and(|cost| cost > 0.0));
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(directory.path().join("agent/sessions/parent.jsonl"))
            .unwrap();
        writeln!(log, "{}", message("def05678", "2026-07-12T14:01:00Z")).unwrap();
        let refreshed = scan(&storage, directory.path(), "account-a");
        assert_eq!(
            refreshed
                .events
                .iter()
                .map(|event| event.total)
                .sum::<u64>(),
            360
        );
        assert_eq!(
            scan(&storage, directory.path(), "account-a").events.len(),
            2
        );
    }

    #[test]
    fn forks_deduplicate_inherited_calls_but_not_reused_short_ids() {
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        write_session(
            directory.path(),
            "fork.jsonl",
            &[
                message("abc01234", "2026-07-12T14:00:00Z"),
                message("abc01234", "2026-07-12T14:01:00Z"),
            ],
        );
        let outcome = scan(&storage, directory.path(), "account-a");
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(
            outcome.events.iter().map(|event| event.total).sum::<u64>(),
            360
        );
    }

    #[test]
    fn task_summary_does_not_duplicate_nested_child_usage() {
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let mut summary = message("1234abcd", "2026-07-12T14:00:00Z");
        summary["message"]["role"] = "toolResult".into();
        summary["message"]["toolName"] = "task".into();
        write_session(directory.path(), "parent.jsonl", &[summary]);
        write_session(
            directory.path(),
            "parent/child.jsonl",
            &[message("abc01234", "2026-07-12T14:00:00Z")],
        );
        let outcome = scan(&storage, directory.path(), "account-a");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].total, 180);
    }

    #[test]
    fn mismatched_account_does_not_include_session_usage() {
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let outcome = scan(&storage, directory.path(), "account-b");
        assert!(!outcome.included);
        assert!(outcome.events.is_empty());
        assert!(outcome.weekly_anchors.is_empty());
    }

    #[test]
    fn missing_or_unreadable_quota_history_does_not_block_session_tokens() {
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let profile = Connection::open(directory.path().join("agent/agent.db")).unwrap();
        for ddl in [
            "DROP TABLE usage_history",
            "CREATE TABLE usage_history (unexpected_column INTEGER)",
        ] {
            profile.execute_batch(ddl).unwrap();
            let outcome = scan(&storage, directory.path(), "account-a");
            assert!(outcome.included);
            assert_eq!(outcome.events[0].total, 180);
            assert!(outcome.weekly_anchors.is_empty());
        }
    }

    #[test]
    fn response_ids_deduplicate_but_anonymous_equal_usage_remains_independent() {
        use std::io::Write;
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let mut first = message("abc01234", "2026-07-12T14:00:00Z");
        first["message"]["responseId"] = "resp-unique".into();
        let mut copied = first.clone();
        copied["id"] = "def05678".into();
        let mut anonymous = message("ignored", "2026-07-12T14:00:00Z");
        anonymous.as_object_mut().unwrap().remove("id");
        write_session(directory.path(), "parent.jsonl", &[first]);
        write_session(
            directory.path(),
            "copy.jsonl",
            &[copied, anonymous.clone(), anonymous.clone()],
        );
        let outcome = scan(&storage, directory.path(), "account-a");
        assert_eq!(outcome.events.len(), 3);
        assert_eq!(
            outcome.events.iter().map(|event| event.total).sum::<u64>(),
            540
        );
        let sessions = directory.path().join("agent/sessions");
        fs::copy(sessions.join("copy.jsonl"), sessions.join("mirror.jsonl")).unwrap();
        fs::rename(sessions.join("copy.jsonl"), sessions.join("moved.jsonl")).unwrap();
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(sessions.join("moved.jsonl"))
            .unwrap();
        writeln!(file, "{anonymous}").unwrap();
        drop(file);
        assert_eq!(
            scan(&storage, directory.path(), "account-a").events.len(),
            4
        );
        let auth = Connection::open(directory.path().join("agent/agent.db")).unwrap();
        auth.execute(
            "UPDATE auth_credentials SET data = ?1 WHERE provider = 'openai-codex'",
            [serde_json::json!({"accountId": "account-b"}).to_string()],
        )
        .unwrap();
        assert!(!scan(&storage, directory.path(), "account-b").included);
        auth.execute(
            "UPDATE auth_credentials SET data = ?1 WHERE provider = 'openai-codex'",
            [serde_json::json!({"accountId": "account-a"}).to_string()],
        )
        .unwrap();
        fs::remove_dir_all(sessions).unwrap();
        drop(storage);
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let retained = scan(&storage, directory.path(), "account-a");
        assert_eq!(retained.events.len(), 4);
        assert_eq!(
            retained.events.iter().map(|event| event.total).sum::<u64>(),
            720
        );
    }

    #[test]
    fn deleted_legacy_cache_restores_anonymous_occurrences_without_recounting_first() {
        let directory = tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let mut anonymous = message("ignored", "2026-07-12T14:00:00Z");
        anonymous.as_object_mut().unwrap().remove("id");
        write_session(
            directory.path(),
            "legacy.jsonl",
            &[anonymous.clone(), anonymous],
        );
        let sessions = directory.path().join("agent/sessions");
        let path = sessions.join("legacy.jsonl");
        let events = parse_jsonl(&fs::read_to_string(&path).unwrap());
        storage
            .record_usage_events("omp", "", 1, &events[..1], |event| {
                super::super::log_usage::usage_event_key(&(
                    &event.session_id,
                    event.timestamp,
                    &event.model,
                ))
            })
            .unwrap();
        let mut legacy = serde_json::to_value(&events).unwrap();
        for event in legacy.as_array_mut().unwrap() {
            let event = event.as_object_mut().unwrap();
            event.remove("anonymous_occurrence");
            event.remove("speed");
            event.remove("cost_recovery_allowed");
            event.insert("is_fast".into(), serde_json::json!(true));
        }
        storage
            .save_log_events(
                "omp",
                &path,
                0,
                0,
                &serde_json::json!({"schema_version": 2, "events": legacy}).to_string(),
            )
            .unwrap();
        fs::remove_file(path).unwrap();
        let pricing = ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("gpt-test".into(), ModelRates::new(4.0, 20.0))]),
                ..PricingCatalog::default()
            },
            PricingCatalog::default(),
        );
        let outcome = scan_sessions_into(
            &storage,
            SessionSource {
                directory: &sessions,
                cache_key: "omp",
                identity_key: "",
                label: "Oh My Pi",
                allowed_models: &[],
            },
            Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap(),
            &pricing,
            None,
            None,
            &mut DailyUsageAccumulator::default(),
            &mut DailyUsageAccumulator::default(),
            &mut DailyUsageAccumulator::default(),
        )
        .unwrap();
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(
            outcome.events.iter().map(|event| event.total).sum::<u64>(),
            360
        );
    }

    #[test]
    fn unknown_models_mark_each_active_cycle_incomplete_and_reach_history() {
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let mut unknown = message("def05678", "2026-07-12T14:00:00Z");
        unknown["message"]["model"] = "unknown-omp-model".into();
        write_session(directory.path(), "unknown.jsonl", &[unknown]);
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
        let pricing = ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("gpt-test".into(), ModelRates::new(4.0, 20.0))]),
                ..PricingCatalog::default()
            },
            PricingCatalog::default(),
        );
        let mut daily = DailyUsageAccumulator::default();
        let mut session = DailyUsageAccumulator::default();
        let mut weekly = DailyUsageAccumulator::default();
        let outcome = scan_home_into(
            &storage,
            directory.path(),
            now,
            &pricing,
            Some("account-a"),
            Some(now - chrono::Duration::hours(5)),
            Some(now - chrono::Duration::days(7)),
            &mut daily,
            &mut session,
            &mut weekly,
        )
        .unwrap();
        assert!(outcome
            .events
            .iter()
            .any(|event| event.model == "unknown-omp-model" && event.cost.is_none()));
        for accumulator in [daily, session, weekly] {
            let period = accumulator.build(now, "test").last_30_days.unwrap();
            assert!(!period.estimate_complete);
            assert_eq!(period.unknown_models, ["unknown-omp-model"]);
            assert_eq!(period.tokens, 360);
        }
    }

    #[test]
    fn matching_account_usage_is_folded_into_each_active_cycle() {
        let directory = tempdir().unwrap();
        create_databases(directory.path(), "account-a");
        let now = Utc.with_ymd_and_hms(2026, 7, 12, 14, 0, 0).unwrap();
        let pricing = ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("gpt-test".into(), ModelRates::new(4.0, 20.0))]),
                ..PricingCatalog::default()
            },
            PricingCatalog::default(),
        );
        let mut all = DailyUsageAccumulator::default();
        let mut session = DailyUsageAccumulator::default();
        let mut weekly = DailyUsageAccumulator::default();

        let outcome = scan_home_into(
            &Storage::open(&directory.path().join("cache.db")).unwrap(),
            directory.path(),
            now,
            &pricing,
            Some("account-a"),
            Some(now - chrono::Duration::hours(5)),
            Some(now - chrono::Duration::days(7)),
            &mut all,
            &mut session,
            &mut weekly,
        )
        .unwrap();

        assert!(outcome.included);
        for history in [
            all.build(now, "test"),
            session.build(now, "test"),
            weekly.build(now, "test"),
        ] {
            let period = history.last_30_days.unwrap();
            assert_eq!(period.tokens, 180);
            let variants = period.model_breakdown.unwrap().models[0]
                .variants
                .clone()
                .unwrap();
            assert_eq!(variants[0].model, "Oh My Pi");
        }
    }
}
