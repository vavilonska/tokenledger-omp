use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
};

use chrono::{DateTime, Days, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use walkdir::WalkDir;

use crate::{
    pricing::{ModelPricing, RequestSpeed, TokenBreakdown},
    storage::Storage,
};

use super::{
    antigravity::{
        file_receipt,
        local_usage::{safe_model_name, LocalEvent, PiObservation},
        statusline::{LocalDirectory, SnapshotError},
    },
    codex::observations::Evidence,
    daily_usage::DailyUsageAccumulator,
    log_usage::{self, parse_log_timestamp, LogCacheError},
    omp_usage::activity::JournalActivity,
};

// v7 also requires explicit time zones for Codex activity evidence.
const LOG_CACHE_SCHEMA_VERSION: u8 = 7;
const PI_RECEIPTS: &str = "pi-antigravity";
// Only v3 receipts prove a guarded parse including the model-independent request digest.
const COMMITTED: &str = r#"{"schema_version":3}"#;
const MAX_FILES_AND_DIRS: usize = 16_384;
const MAX_DEPTH: usize = 16;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 256 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 1024 * 1024;
const MAX_EVENTS: usize = 100_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct PiUsageEvent {
    id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    // Keep pi's v5 request key without saving raw Antigravity message/session identifiers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    antigravity_key: Option<String>,
    // A second digest groups different model spellings without rekeying v5 facts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    antigravity_request: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    antigravity_conflict: bool,
    timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    codex_auxiliary: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    codex_conflict: bool,
    // Calendar metering can accept an assumed offset. Never turn it into
    // an exact, permanent coverage veto, even on journal-only replay.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    codex_time_unverified: bool,
    // Proven session + initiating request only. Never infer this from an
    // assistant's timestamp, model, or the path of a copied session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codex_request: Option<String>,
    card_id: String,
    model: String,
    // Pi's usage.cost.total, never an amount computed by our pricing catalog.
    carried_cost: Option<f64>,
    tokens: PiTokenBreakdown,
    reported_total_tokens: u64,
    #[serde(default)]
    cache_usage: Option<(u64, u64)>,
    #[serde(default)]
    pricing_complete: Option<bool>,
    // The carried USD amount does not prove this request's tier.
    #[serde(default)]
    codex_speed: Option<RequestSpeed>,
}

impl PiUsageEvent {
    fn event_key(&self) -> Result<String, serde_json::Error> {
        if let Some(key) = &self.antigravity_key {
            return Ok(key.clone());
        }
        if self.codex_auxiliary {
            return log_usage::usage_event_key(&(
                "pi-codex-auxiliary",
                &self.id,
                self.timestamp,
                &self.model,
                self.id.is_none().then_some(&self.session_id),
            ));
        }
        super::log_usage::usage_event_key(&(
            &self.id,
            self.timestamp,
            &self.card_id,
            &self.model,
            self.id.is_none().then_some(&self.session_id),
        ))
    }

    fn redact_antigravity(&mut self) {
        // Hash before normalization: copies, older parser caches and retained events must
        // still address the exact same ledger row, including the session fallback for no id.
        let redacted = self
            .antigravity_key
            .as_ref()
            .is_some_and(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()));
        if !redacted || self.id.is_some() || self.session_id.is_some() {
            self.antigravity_key = None;
            self.antigravity_request =
                self.id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty())
                    .map(|id| {
                        log_usage::usage_event_key(&("pi", &self.card_id, self.timestamp, id))
                            .expect("pi request identity is serializable")
                    });
            if self.antigravity_request.is_none() {
                self.pricing_complete = Some(false);
            }
            self.antigravity_key = Some(
                self.event_key()
                    .expect("pi request identity is serializable"),
            );
        }
        if self
            .antigravity_request
            .as_ref()
            .is_some_and(|key| key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            self.antigravity_request = None;
        }
        self.id = None;
        self.session_id = None;
        if !safe_model_name(&self.model) {
            self.model.clear();
        }
    }

    fn independent_cost(&self) -> Option<f64> {
        self.carried_cost.filter(|cost| *cost > 0.0)
    }

    fn merge_reported_cost(&self, retained: &Self) -> Option<Self> {
        if self.card_id == "antigravity" {
            // A prior receipt or recovered redacted v5 cache may lack the second digest.
            // Keep any stronger identity proof for the same immutable v5 key.
            let conflict = retained.antigravity_conflict
                || self.antigravity_conflict
                || self.tokens != retained.tokens
                || self.reported_total_tokens != retained.reported_total_tokens
                || self
                    .cache_usage
                    .zip(retained.cache_usage)
                    .is_some_and(|(a, b)| a != b)
                || self
                    .pricing_complete
                    .zip(retained.pricing_complete)
                    .is_some_and(|(a, b)| a != b)
                || self
                    .antigravity_request
                    .as_ref()
                    .zip(retained.antigravity_request.as_ref())
                    .is_some_and(|(a, b)| a != b);
            let missing_identity =
                self.antigravity_request.is_none() && retained.antigravity_request.is_some();
            if conflict || missing_identity {
                let mut merged = self.clone();
                if missing_identity {
                    merged
                        .antigravity_request
                        .clone_from(&retained.antigravity_request);
                }
                merged.carried_cost = self
                    .independent_cost()
                    .or_else(|| retained.independent_cost());
                if conflict {
                    // Keep one observed subtotal, independent of which copy arrived
                    // last. A zero copy cannot retract a previously measured request.
                    if retained.reported_total_tokens > merged.reported_total_tokens {
                        merged.reported_total_tokens = retained.reported_total_tokens;
                        merged.tokens = retained.tokens;
                    }
                    merged.antigravity_conflict = true;
                    merged.cache_usage = None;
                    merged.pricing_complete = Some(false);
                }
                return Some(merged);
            }
        }
        if self.card_id == "codex" {
            // A fork may keep the assistant row but omit the user turn. A
            // later copy cannot retract the earlier witnessed start.
            let started_ms = match (self.started_ms, retained.started_ms) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            // A verified copy must establish the actual retained interval,
            // not just a later start for the same assistant row.
            let codex_time_unverified = (self.codex_time_unverified
                || self.started_ms != started_ms)
                && (retained.codex_time_unverified || retained.started_ms != started_ms);
            let codex_conflict = self.codex_conflict
                || retained.codex_conflict
                || self.tokens != retained.tokens
                || self.reported_total_tokens != retained.reported_total_tokens
                || self
                    .cache_usage
                    .zip(retained.cache_usage)
                    .is_some_and(|(a, b)| a != b)
                || self
                    .codex_speed
                    .zip(retained.codex_speed)
                    .is_some_and(|(a, b)| a != b)
                || self
                    .started_ms
                    .zip(retained.started_ms)
                    .is_some_and(|(a, b)| a != b)
                || self
                    .codex_request
                    .as_ref()
                    .zip(retained.codex_request.as_ref())
                    .is_some_and(|(a, b)| a != b);
            // Never move a completion proof onto an earlier, unrelated start
            // just because the metering key collapsed two copies.
            let request = self
                .codex_request
                .as_ref()
                .filter(|_| self.started_ms == started_ms)
                .or_else(|| {
                    retained
                        .codex_request
                        .as_ref()
                        .filter(|_| retained.started_ms == started_ms)
                })
                .filter(|_| !codex_conflict && !codex_time_unverified);
            return (started_ms != self.started_ms
                || codex_conflict != self.codex_conflict
                || codex_time_unverified != self.codex_time_unverified
                || request != self.codex_request.as_ref())
            .then(|| Self {
                started_ms,
                codex_conflict,
                codex_time_unverified,
                codex_request: request.cloned(),
                ..self.clone()
            });
        }
        if self.independent_cost().is_some() {
            return None;
        }
        // Carry forward only the same request's reported amount, not its token buckets.
        Some(Self {
            carried_cost: Some(retained.independent_cost()?),
            ..self.clone()
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct PiTokenBreakdown {
    input: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    #[serde(default)]
    cache_write_12h: u64,
    cache_read: u64,
    output: u64,
}

impl PiTokenBreakdown {
    fn pricing_tokens(self) -> TokenBreakdown {
        TokenBreakdown {
            input: self.input,
            cache_write_5m: self.cache_write_5m,
            cache_write_1h: self.cache_write_1h,
            cache_write_12h: self.cache_write_12h,
            cache_read: self.cache_read,
            output: self.output,
            speed: RequestSpeed::Standard,
        }
    }

    fn checked_total(self) -> Option<u64> {
        [
            self.input,
            self.cache_write_5m,
            self.cache_write_1h,
            self.cache_write_12h,
            self.cache_read,
            self.output,
        ]
        .into_iter()
        .try_fold(0_u64, u64::checked_add)
    }
}

#[derive(Default)]
pub(super) struct CodexPi {
    events: Vec<PiUsageEvent>,
    pub evidence: Evidence,
}

impl CodexPi {
    // pi has always contributed only to daily totals. Callers must not
    // extrapolate a weekly subtotal over an interval with pi activity.
    pub(super) fn aggregate_into(
        &self,
        now: DateTime<Utc>,
        pricing: &ModelPricing,
        accumulator: &mut DailyUsageAccumulator,
    ) -> bool {
        aggregate_into(
            &self.events,
            "codex",
            since_date(now),
            now,
            pricing,
            accumulator,
        )
    }
}

pub(super) fn retain_codex(
    storage: &Storage,
    account_identity: Option<&str>,
    from: Option<DateTime<Utc>>,
) -> Result<CodexPi, LogCacheError> {
    retain_codex_in(
        storage,
        &configured_sessions_directory(),
        account_identity,
        from,
    )
}

pub(super) fn retain_codex_in(
    storage: &Storage,
    directory: &Path,
    account_identity: Option<&str>,
    from: Option<DateTime<Utc>>,
) -> Result<CodexPi, LogCacheError> {
    let identity = account_identity.unwrap_or_default();
    let (paths, discovered) = discover_files(directory);
    let mut evidence = Evidence {
        complete: discovered && !identity.trim().is_empty(),
        ..Evidence::default()
    };
    let record = |events: &mut Vec<PiUsageEvent>| {
        events.retain(|event| event.card_id == "codex");
        storage.record_usage_events_merged(
            "pi",
            identity,
            1,
            events,
            PiUsageEvent::event_key,
            PiUsageEvent::merge_reported_cost,
        )
    };
    let mut retired = Vec::new();
    for (path, committed) in
        storage.unlisted_pi_logs(identity, log_usage::PI_CODEX_PARSER, &paths)?
    {
        match path.try_exists() {
            Ok(true) => continue,
            Err(_) => {
                evidence.complete = false;
                continue;
            }
            Ok(false) => {}
        }
        if committed {
            storage.prune_committed_pi_log(&path, identity, log_usage::PI_CODEX_PARSER)?;
            continue;
        }
        let Some(json) = storage.guarded_log_payload("pi", &path, None, |_| true)? else {
            continue;
        };
        let Some(mut events) =
            log_usage::unscoped_cached_events::<PiUsageEvent>(&json, 1..=LOG_CACHE_SCHEMA_VERSION)
        else {
            evidence.complete = false;
            continue;
        };
        // A shared legacy cache can restore metering, not a request link.
        // Only the owner journal or a fresh source parse can supply one.
        for event in &mut events {
            event.codex_request = None;
        }
        let count = events.len();
        record(&mut events)?;
        if count == events.len() {
            retired.push((path, json));
        } else {
            storage.mark_pi_recovered(&path, identity, log_usage::PI_CODEX_PARSER, &json)?;
        }
    }
    storage.prune_recovered_log_events("pi", &retired)?;
    for path in &paths {
        evidence.complete &= log_usage::retain_pi_log(
            storage,
            path,
            identity,
            LOG_CACHE_SCHEMA_VERSION,
            &mut evidence.activity,
            |content, pending| parse_jsonl(content, pending, Some(&mut evidence.links)),
            record,
        )?;
    }
    storage.sync_pi_open(
        identity,
        evidence
            .activity
            .iter()
            .filter_map(|&(start, end)| (end == i64::MAX).then_some(start))
            .min(),
    )?;

    // Both newly journaled rows and an open turn can invalidate a checkpoint
    // during this very scan. Do not pair an archived suffix with a full replay.
    let since = match from {
        Some(cut) if storage.archive_valid(identity, cut)? => cut.timestamp_millis() - 600_000,
        _ => i64::MIN,
    };
    let mut events = storage.pi_replay::<PiUsageEvent>(identity, since)?;
    events.retain(|event| event.card_id == "codex" && event.timestamp.timestamp_millis() >= since);
    evidence.activity.reserve(events.len());
    for event in &mut events {
        let end = event.timestamp.timestamp_millis();
        let start = event.started_ms.unwrap_or(end);
        evidence.activity.push((start, end));
        if start > end || start < 1_000_000_000_000 || event.codex_time_unverified {
            evidence.complete = false;
            continue;
        }
        if event.id.as_deref().is_none_or(|id| id.trim().is_empty()) {
            evidence.complete = false;
        }
        if event.codex_conflict {
            // The key fixes the end; merge_reported_cost retains the earliest
            // witnessed start. Only this interval loses its attestation.
            evidence.conflicts.push((start, end));
        } else if let Some(digest) = event.codex_request.take().filter(|digest| {
            !event.codex_auxiliary
                && start < end
                && digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            evidence.links.push((start, end, digest));
        }
    }
    if !evidence.complete {
        evidence.links.clear();
    }
    Ok(CodexPi { events, evidence })
}

/// Folds usage written by pi into the card of the underlying model provider. Returns whether at
/// least one event contributed usage or an unknown-model marker to that card.
pub fn scan_into(
    storage: &Storage,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    card_id: &str,
    account_identity: Option<&str>,
    accumulator: &mut DailyUsageAccumulator,
) -> Result<bool, LogCacheError> {
    scan_directory_into(
        storage,
        &configured_sessions_directory(),
        now,
        pricing,
        card_id,
        account_identity,
        accumulator,
    )
}

fn configured_sessions_directory() -> PathBuf {
    sessions_directory(
        env_text("PI_CODING_AGENT_SESSION_DIR").as_deref(),
        env_text("PI_CODING_AGENT_DIR").as_deref(),
        &home_directory(),
    )
}

fn scan_directory_into(
    storage: &Storage,
    directory: &Path,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    card_id: &str,
    account_identity: Option<&str>,
    accumulator: &mut DailyUsageAccumulator,
) -> Result<bool, LogCacheError> {
    let (events, _) = retained_events(storage, directory, card_id, account_identity)?;
    Ok(aggregate_into(
        &events,
        card_id,
        since_date(now),
        now,
        pricing,
        accumulator,
    ))
}

fn since_date(now: DateTime<Utc>) -> NaiveDate {
    now.with_timezone(&Local)
        .date_naive()
        .checked_sub_days(Days::new(29))
        .unwrap_or(NaiveDate::MIN)
}

pub(super) fn antigravity_events(
    storage: &Storage,
) -> Result<(Vec<PiObservation>, bool), LogCacheError> {
    antigravity_events_in(storage, &configured_sessions_directory())
}

pub(super) fn antigravity_events_in(
    storage: &Storage,
    directory: &Path,
) -> Result<(Vec<PiObservation>, bool), LogCacheError> {
    let mut scan = AntigravityScan {
        storage,
        remaining_entries: MAX_FILES_AND_DIRS,
        remaining_bytes: MAX_SCAN_BYTES,
        remaining_events: MAX_EVENTS,
        current: HashMap::new(),
        receipts: HashSet::new(),
        partial: false,
    };
    // Never canonicalize an unchecked path: that would follow a symlink or junction
    // before LocalDirectory can validate the root and all of its ancestors.
    if directory
        .components()
        .any(|part| part == Component::ParentDir)
    {
        scan.partial = true;
    } else {
        let mut root = legacy_cache_root(directory);
        let handle = LocalDirectory::open(directory);
        match &handle {
            Ok(directory) => scan.visit(directory, &mut root, 0)?,
            Err(SnapshotError::Missing) => {}
            Err(_) => scan.partial = true,
        }
        scan.migrate_shared_cache(&root, handle.as_ref())?;
    }
    if !scan.partial {
        storage.prune_log_events(PI_RECEIPTS, &scan.receipts)?;
    }
    let events = storage.load_usage_events::<PiUsageEvent>("pi", "", 1)?;
    let result = events
        .into_iter()
        // The unscoped pi ledger is shared by multiple provider cards.
        .filter(|event| event.card_id == "antigravity")
        .map(|mut event| {
            event.redact_antigravity();
            // A carried amount is not an API list price or proof of a complete split.
            PiObservation {
                request: event.antigravity_request,
                event: LocalEvent {
                    timestamp: event.timestamp,
                    model: event.model,
                    source: "pi",
                    tokens: event.tokens.pricing_tokens(),
                    total: event.reported_total_tokens,
                    cache_usage: event.cache_usage,
                    pricing_complete: !event.antigravity_conflict
                        && event.pricing_complete == Some(true)
                        && event.cache_usage.is_some()
                        && event.tokens.checked_total() == Some(event.reported_total_tokens),
                },
            }
        })
        .collect();
    Ok((result, scan.partial))
}

fn legacy_cache_root(directory: &Path) -> PathBuf {
    // v5 used canonicalized Windows paths. Match their verbatim drive spelling
    // lexically, without looking up a drive, following links or opening a path.
    #[cfg(windows)]
    if matches!(directory.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), std::path::Prefix::Disk(_)))
    {
        let mut name = std::ffi::OsString::from(r"\\?\");
        name.push(directory);
        return name.into();
    }
    directory.to_path_buf()
}

#[derive(Clone, Copy)]
enum CacheSource {
    Committed,
    Missing,
    Unavailable,
}

struct AntigravityScan<'a> {
    storage: &'a Storage,
    remaining_entries: usize,
    remaining_bytes: u64,
    remaining_events: usize,
    current: HashMap<PathBuf, CacheSource>,
    receipts: HashSet<PathBuf>,
    partial: bool,
}

impl AntigravityScan<'_> {
    fn visit(
        &mut self,
        directory: &LocalDirectory,
        path: &mut PathBuf,
        depth: usize,
    ) -> Result<(), LogCacheError> {
        let mut result = Ok(());
        let walked = directory.visit(self.remaining_entries, |name, is_directory| {
            if result.is_err() || self.remaining_entries == 0 {
                self.partial = true;
                return;
            }
            self.remaining_entries -= 1;
            if !is_directory && Path::new(name).extension().is_none_or(|ext| ext != "jsonl") {
                return;
            }
            path.push(name);
            if is_directory {
                match directory.directory(name) {
                    Ok(child) if depth < MAX_DEPTH => result = self.visit(&child, path, depth + 1),
                    _ => self.partial = true,
                }
            } else {
                let source = match directory.file(name) {
                    Ok(file) => self.read_file(&file, path),
                    Err(_) => {
                        self.partial = true;
                        Ok(CacheSource::Unavailable)
                    }
                };
                result = source.map(|source| {
                    self.current.insert(path.clone(), source);
                });
            }
            path.pop();
        });
        self.partial |= walked.is_err();
        result
    }

    fn read_file(&mut self, file: &fs::File, path: &Path) -> Result<CacheSource, LogCacheError> {
        let Some(stamp) =
            log_usage::guarded_fingerprint(file).filter(|stamp| stamp.size <= MAX_FILE_BYTES)
        else {
            self.partial = true;
            return Ok(CacheSource::Unavailable);
        };
        let receipt = file_receipt(file, &path)?;
        if self
            .storage
            .load_log_events(PI_RECEIPTS, &receipt, stamp.size, stamp.modified_nanos)?
            .as_deref()
            == Some(COMMITTED)
        {
            self.receipts.insert(receipt);
            return Ok(CacheSource::Committed);
        }
        let Some(rest) = self.remaining_bytes.checked_sub(stamp.size) else {
            self.partial = true;
            return Ok(CacheSource::Unavailable);
        };
        self.remaining_bytes = rest;
        // A shared v5 hit only matches path, size and mtime. It cannot attest
        // to the opened file identity and must never earn a guarded receipt.
        let Some(content) = log_usage::read_guarded_log(file, stamp) else {
            self.partial = true;
            return Ok(CacheSource::Unavailable);
        };
        let (events, incomplete) = parse_antigravity(&content, self.remaining_events);
        self.record(&events)?;
        if incomplete {
            self.partial = true;
            return Ok(CacheSource::Unavailable);
        }
        self.storage.save_log_events(
            PI_RECEIPTS,
            &receipt,
            stamp.size,
            stamp.modified_nanos,
            COMMITTED,
        )?;
        self.receipts.insert(receipt);
        Ok(CacheSource::Committed)
    }

    fn record(&mut self, events: &[PiUsageEvent]) -> Result<(), LogCacheError> {
        self.remaining_events -= events.len();
        self.storage.record_usage_events_merged(
            "pi",
            "",
            1,
            events,
            PiUsageEvent::event_key,
            PiUsageEvent::merge_reported_cost,
        )?;
        Ok(())
    }

    fn migrate_shared_cache(
        &mut self,
        root: &Path,
        handle: Result<&LocalDirectory, &SnapshotError>,
    ) -> Result<(), LogCacheError> {
        // Migration is independent of current fingerprints and receipt hits.
        // Only a proven missing source may contribute legacy accounting facts.
        let mut remaining = MAX_SCAN_BYTES;
        for (path, json) in self.storage.antigravity_pi_cache_rows()? {
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            if relative.extension().is_none_or(|ext| ext != "jsonl")
                || relative.components().count() > MAX_DEPTH + 1
                || !relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                continue;
            }
            let Some(rest) = remaining.checked_sub(json.len() as u64) else {
                self.partial = true;
                break;
            };
            remaining = rest;
            let source = match self.current.get(&path) {
                Some(source) => *source,
                None => match handle {
                    Err(SnapshotError::Missing) => CacheSource::Missing,
                    Ok(root) if self.remaining_entries != 0 => {
                        self.remaining_entries -= 1;
                        match open_relative(root, relative) {
                            Err(SnapshotError::Missing) => CacheSource::Missing,
                            _ => CacheSource::Unavailable,
                        }
                    }
                    _ => CacheSource::Unavailable,
                },
            };
            self.migrate_cache_entry(path, json, source)?;
        }
        Ok(())
    }

    fn migrate_cache_entry(
        &mut self,
        path: PathBuf,
        json: String,
        mut source: CacheSource,
    ) -> Result<(), LogCacheError> {
        let Some(mut events) =
            log_usage::unscoped_cached_events::<PiUsageEvent>(&json, 1..=LOG_CACHE_SCHEMA_VERSION)
        else {
            return Ok(());
        };
        events.retain(|event| event.card_id == "antigravity");
        if events.is_empty() {
            return Ok(());
        }
        if matches!(source, CacheSource::Missing) && events.len() > self.remaining_events {
            source = CacheSource::Unavailable;
        }
        if !matches!(source, CacheSource::Committed) {
            for event in &mut events {
                event.redact_antigravity();
            }
        }
        if matches!(source, CacheSource::Missing) {
            self.record(&events)?;
        }
        // A denied, unstable or over-limit source is neither committed nor missing.
        // Sanitize its cache in place, keeping evidence for a later, authorized scan.
        // Otherwise remove AG rows to prevent later resurrection of stale facts.
        let mut envelope: Value = serde_json::from_str(&json)?;
        let Some(rows) = envelope.get_mut("events").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        if matches!(source, CacheSource::Unavailable) {
            self.partial = true;
            for (row, event) in rows
                .iter_mut()
                .filter(|row| row["card_id"] == "antigravity")
                .zip(events)
            {
                *row = serde_json::to_value(event)?;
            }
        } else {
            rows.retain(|row| row["card_id"] != "antigravity");
        }
        if rows.is_empty() {
            self.storage
                .prune_recovered_log_events("pi", &[(path, json)])?;
        } else {
            let replacement = serde_json::to_string(&envelope)?;
            if replacement != json {
                self.storage
                    .replace_log_cache_payload("pi", &path, &json, &replacement)?;
            }
        }
        Ok(())
    }
}

fn open_relative(root: &LocalDirectory, relative: &Path) -> Result<fs::File, SnapshotError> {
    let mut current = None;
    let mut parts = relative.iter().peekable();
    while let Some(part) = parts.next() {
        let name = part.to_str().ok_or(SnapshotError::UnsafePath)?;
        let parent = current.as_ref().unwrap_or(root);
        if parts.peek().is_none() {
            return parent.file(name);
        }
        current = Some(parent.directory(name)?);
    }
    Err(SnapshotError::UnsafePath)
}

fn parse_antigravity(content: &str, limit: usize) -> (Vec<PiUsageEvent>, bool) {
    // Only parse fields used for attribution and accounting. Serde skips transcript
    // content, tool calls and other provider data without allocating their values.
    #[derive(Deserialize)]
    struct Entry {
        #[serde(rename = "type")]
        kind: String,
        id: Option<String>,
        timestamp: Option<String>,
        message: Option<Message>,
    }
    #[derive(Deserialize)]
    struct Message {
        role: Option<String>,
        provider: Option<String>,
        model: Option<String>,
        usage: Option<serde_json::Map<String, Value>>,
    }
    let mut events = Vec::new();
    let mut session_id = None;
    let mut partial = false;
    for line in content.lines().filter(|line| !line.trim().is_empty()) {
        if line.len() > MAX_LINE_BYTES {
            partial = true;
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Entry>(line) else {
            partial = true;
            continue;
        };
        if entry.kind == "session" {
            session_id = entry.id;
            continue;
        }
        let Some(message) = entry.message else {
            continue;
        };
        if entry.kind != "message"
            || message.role.as_deref() != Some("assistant")
            || message.provider.as_deref() != Some("google-antigravity")
        {
            continue;
        }
        let Some(usage) = message.usage else { continue };
        let Some(timestamp) = entry.timestamp.as_deref().and_then(parse_log_timestamp) else {
            partial = true;
            continue;
        };
        if events.len() >= limit {
            partial = true;
            break;
        }
        let mut event = usage_event(
            &usage,
            "antigravity",
            entry.id,
            timestamp,
            message.model.as_deref(),
            None,
        );
        if event.id.is_none() {
            event.session_id.clone_from(&session_id);
        }
        event.redact_antigravity();
        events.push(event);
    }
    (events, partial)
}

fn retained_events(
    storage: &Storage,
    directory: &Path,
    card_id: &str,
    account_identity: Option<&str>,
) -> Result<(Vec<PiUsageEvent>, Evidence), LogCacheError> {
    if card_id == "codex" {
        let pi = retain_codex_in(storage, directory, account_identity, None)?;
        return Ok((pi.events, pi.evidence));
    }
    let (paths, discovered) = discover_files(directory);
    let activity = RefCell::new(Vec::new());
    let (mut events, read) = log_usage::retain_log_usage_with_evidence_merge(
        storage,
        "pi",
        account_identity.unwrap_or_default(),
        card_id,
        LOG_CACHE_SCHEMA_VERSION,
        5,
        1,
        &paths,
        |content| {
            let mut pending = activity.borrow_mut();
            let before = pending.len();
            let (events, complete) = parse_jsonl(content, &mut pending, None);
            (events, complete && pending.len() == before)
        },
        PiUsageEvent::event_key,
        |event| event.card_id != "antigravity" && event.card_id == card_id,
        PiUsageEvent::merge_reported_cost,
    )?;
    // The journal may be shared by cards with the same identity key.
    events.retain(|event| event.card_id == card_id);
    Ok((
        events,
        Evidence {
            activity: activity.into_inner(),
            complete: discovered && read,
            ..Evidence::default()
        },
    ))
}

fn sessions_directory(
    session_override: Option<&str>,
    config_override: Option<&str>,
    home: &Path,
) -> PathBuf {
    if let Some(path) = session_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return expand_home(path, home);
    }
    if let Some(path) = config_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return expand_home(path, home).join("sessions");
    }
    home.join(".pi").join("agent").join("sessions")
}

fn discover_files(directory: &Path) -> (Vec<PathBuf>, bool) {
    let directory = match fs::canonicalize(directory) {
        Ok(directory) => directory,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                Vec::new(),
                fs::symlink_metadata(directory)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            );
        }
        Err(_) => return (Vec::new(), false),
    };
    let mut complete = directory.is_dir();
    let mut paths = WalkDir::new(directory)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| match entry {
            Ok(entry) if !entry.path_is_symlink() => Some(entry),
            _ => {
                complete = false;
                None
            }
        })
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
        })
        .map(|entry| entry.into_path())
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    (paths, complete)
}

fn parse_jsonl(
    content: &str,
    pending: &mut Vec<(i64, i64)>,
    mut links: Option<&mut Vec<(i64, i64, String)>>,
) -> (Vec<PiUsageEvent>, bool) {
    let collect_links = links.is_some();
    let mut finish = |activity: JournalActivity, session: Option<&str>| {
        if let Some(links) = links.as_deref_mut() {
            if let Some(link) = activity.pending_link(session) {
                links.push(link);
            }
        }
        activity.finish(pending)
    };
    let mut activity = JournalActivity::default();
    let mut complete = true;
    let mut session_id = None;
    let mut events = Vec::new();
    for line in content.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            if !line.trim().is_empty() {
                activity.invalid();
            }
            continue;
        };
        if entry.get("type").and_then(Value::as_str) == Some("session") {
            complete &= finish(std::mem::take(&mut activity), session_id.as_deref());
            session_id = entry.get("id").and_then(Value::as_str).map(str::to_owned);
            continue;
        }
        let span = activity.observe(&entry);
        if let Some(mut event) = parse_entry(&entry, span) {
            // Antigravity uses its own guarded reader. Never create a new legacy
            // recovery source from a different card's unguarded scan.
            if event.card_id == "antigravity" {
                continue;
            }
            if event.card_id == "codex" {
                event.codex_time_unverified = !activity.time_verified();
                if collect_links && !event.codex_conflict && !event.codex_time_unverified {
                    event.codex_request = activity.take_closed_link(session_id.as_deref());
                }
            }
            if event.card_id != "codex" || event.id.is_none() {
                event.session_id = session_id.clone();
            }
            events.push(event);
        }
    }
    complete &= finish(activity, session_id.as_deref());
    (events, complete)
}

#[cfg(test)]
fn parse_line(line: &str) -> Option<PiUsageEvent> {
    let object = serde_json::from_str::<Value>(line).ok()?;
    parse_entry(&object, JournalActivity::default().observe(&object))
}

fn parse_entry(object: &Value, span: Option<(DateTime<Utc>, Option<i64>)>) -> Option<PiUsageEvent> {
    let auxiliary = object.get("type")?.as_str()? == "model_usage";
    let message = if auxiliary && span.is_some() {
        object.as_object()?
    } else {
        if object.get("type")?.as_str()? != "message" {
            return None;
        }
        let message = object.get("message")?.as_object()?;
        if message.get("role")?.as_str()? != "assistant" {
            return None;
        }
        message
    };
    let card_id = mapped_card(message.get("provider")?.as_str()?)?;
    let usage = message.get("usage")?.as_object()?;
    let (timestamp, started_ms) = if card_id == "codex" {
        span?
    } else {
        (
            parse_log_timestamp(object.get("timestamp")?.as_str()?)?,
            None,
        )
    };
    let (speed, speed_conflict) = if card_id == "codex" {
        pi_codex_speed(message)
    } else {
        (None, false)
    };
    let mut event = usage_event(
        usage,
        card_id,
        object.get("id").and_then(Value::as_str).map(str::to_owned),
        timestamp,
        message.get("model").and_then(Value::as_str),
        speed,
    );
    event.started_ms = started_ms;
    event.codex_auxiliary = auxiliary;
    event.codex_conflict |= speed_conflict;
    Some(event)
}

fn usage_event(
    usage: &serde_json::Map<String, Value>,
    card_id: &str,
    id: Option<String>,
    timestamp: DateTime<Utc>,
    model: Option<&str>,
    codex_speed: Option<RequestSpeed>,
) -> PiUsageEvent {
    let codex = card_id == "codex";
    let strict = codex || card_id == "antigravity";
    let token_number = |key| {
        let value = usage.get(key)?;
        if strict {
            value
                .as_u64()
                .or_else(|| value.as_str()?.trim().parse::<u64>().ok())
        } else {
            unsigned_number(Some(value))
        }
    };
    let input = token_number("input");
    let output = token_number("output");
    let cache_read = token_number("cacheRead");
    let total_write = token_number("cacheWrite");
    let cache_write = total_write.unwrap_or_default();
    let cache_write_1h = token_number("cacheWrite1h").unwrap_or_default();
    let cache_write_12h = if strict {
        token_number("cacheWrite12h").unwrap_or_default()
    } else {
        0
    };
    let long_writes = cache_write_1h.checked_add(cache_write_12h);
    let reported_total = token_number("totalTokens");
    let carried_cost = usage
        .get("cost")
        .and_then(Value::as_object)
        .and_then(|cost| finite_number(cost.get("total")));

    let cache_usage = input
        .zip(cache_read)
        .zip(total_write)
        .and_then(|((input, read), write)| {
            if strict {
                Some((read, input.checked_add(read)?.checked_add(write)?))
            } else {
                Some((read, input.saturating_add(read).saturating_add(write)))
            }
        });
    let tokens = PiTokenBreakdown {
        input: input.unwrap_or_default(),
        cache_write_5m: cache_write.saturating_sub(long_writes.unwrap_or(u64::MAX)),
        cache_write_1h,
        cache_write_12h,
        cache_read: cache_read.unwrap_or_default(),
        output: output.unwrap_or_default(),
    };
    let checked_total = tokens.checked_total();
    let total = if !codex && !usage.contains_key("totalTokens") {
        checked_total
    } else {
        reported_total
    };
    let pricing_complete = total.is_some()
        && total == checked_total
        && long_writes.is_some_and(|long| long <= cache_write)
        && ["cacheWrite1h", "cacheWrite12h"]
            .into_iter()
            .all(|key| !usage.contains_key(key) || token_number(key).is_some())
        && if strict {
            cache_usage.zip(output).is_some()
        } else {
            input.zip(output).is_some()
                && ["cacheRead", "cacheWrite"]
                    .into_iter()
                    .all(|key| !usage.contains_key(key) || token_number(key).is_some())
        };
    // Missing counters are not contradictory counters. Only compare an
    // explicit total with a fully observed split or explicit TTL subtotals.
    let codex_conflict = codex
        && (total_write.is_some_and(|write| long_writes.is_none_or(|long| long > write))
            || (reported_total.is_some()
                && input.zip(output).is_some()
                && cache_read.zip(total_write).is_some()
                && reported_total != checked_total));
    PiUsageEvent {
        cache_usage,
        pricing_complete: Some(pricing_complete),
        codex_speed,
        session_id: None,
        antigravity_key: None,
        antigravity_request: None,
        antigravity_conflict: false,
        id,
        timestamp,
        started_ms: None,
        codex_auxiliary: false,
        codex_conflict,
        codex_time_unverified: false,
        codex_request: None,
        card_id: card_id.to_owned(),
        model: model.unwrap_or_default().trim().to_owned(),
        carried_cost,
        tokens,
        reported_total_tokens: total.unwrap_or_default(),
    }
}

fn pi_codex_speed(message: &serde_json::Map<String, Value>) -> (Option<RequestSpeed>, bool) {
    let mut speed = None;
    for tier in ["serviceTier", "service_tier"]
        .into_iter()
        .filter_map(|key| message.get(key))
    {
        let reported = match tier.as_str() {
            Some("default" | "standard" | "auto") => RequestSpeed::Standard,
            Some("priority" | "fast") => RequestSpeed::Fast,
            Some("ultrafast") => RequestSpeed::Ultrafast,
            _ => return (None, false),
        };
        if speed.is_some_and(|previous| previous != reported) {
            return (None, true);
        }
        speed = Some(reported);
    }
    (speed, false)
}

fn mapped_card(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" | "claude-agent-sdk" => Some("claude"),
        "openai-codex" => Some("codex"),
        "cursor" => Some("cursor"),
        "zai" | "zhipu" => Some("zai"),
        "google-antigravity" => Some("antigravity"),
        "github-copilot" => Some("copilot"),
        _ => None,
    }
}

fn aggregate_into(
    events: &[PiUsageEvent],
    card_id: &str,
    since: NaiveDate,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    accumulator: &mut DailyUsageAccumulator,
) -> bool {
    let mut contributed = false;
    for event in events {
        if event.card_id != card_id || event.timestamp > now || event.codex_auxiliary {
            continue;
        }
        let date = event.timestamp.with_timezone(&Local).date_naive();
        if date < since {
            continue;
        }
        let model = event.model.trim();
        let display_model = if model.is_empty() {
            "Unattributed"
        } else {
            model
        };
        let tokens = event.tokens.pricing_tokens();
        if card_id == "codex" {
            if event.reported_total_tokens == 0 && tokens.total_tokens() == 0 {
                continue;
            }
            let cost = event
                .codex_speed
                .filter(|_| event.pricing_complete == Some(true))
                .and_then(|speed| {
                    super::codex::local_usage::estimate_token_cost(
                        &event.timestamp,
                        model,
                        TokenBreakdown { speed, ..tokens },
                        pricing,
                    )
                });
            if let Some(cost) = cost {
                accumulator.add_variant(
                    date,
                    event.reported_total_tokens,
                    cost,
                    display_model,
                    "pi",
                    event.cache_usage,
                );
            } else {
                if event.reported_total_tokens == 0 {
                    accumulator.mark_incomplete(date);
                } else {
                    accumulator.add_unpriced_variant(
                        date,
                        event.reported_total_tokens,
                        display_model,
                        "pi",
                        event.cache_usage,
                    );
                }
                if !super::codex::local_usage::model_has_rates(&event.timestamp, model, pricing) {
                    accumulator.add_unknown_model(date, display_model);
                }
            }
            contributed = true;
        } else if let Some(cost) = event.independent_cost() {
            accumulator.add_exact(
                date,
                event.reported_total_tokens,
                cost,
                display_model,
                event.cache_usage,
            );
            contributed = true;
        } else if event.reported_total_tokens != 0 || tokens.total_tokens() != 0 {
            // Older pi facts can still establish a consistent split from their recorded buckets.
            let complete = event.pricing_complete.unwrap_or_else(|| {
                event.tokens.checked_total() == Some(event.reported_total_tokens)
            });
            let cost = if complete && !model.is_empty() {
                pricing.estimated_cost_at(model, tokens, true, event.timestamp)
            } else {
                None
            };
            if let Some(cost) = cost {
                accumulator.add(
                    date,
                    event.reported_total_tokens,
                    cost,
                    model,
                    event.cache_usage,
                );
            } else {
                if event.reported_total_tokens == 0 {
                    accumulator.mark_incomplete(date);
                } else {
                    accumulator.add_unpriced_variant(
                        date,
                        event.reported_total_tokens,
                        display_model,
                        "pi",
                        event.cache_usage,
                    );
                }
                if !model.is_empty() && pricing.resolve(model).is_none() {
                    accumulator.add_unknown_model(date, model);
                }
            }
            contributed = true;
        }
    }
    contributed
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    let number = match value? {
        Value::Number(value) => value.as_f64()?,
        Value::String(value) => value.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

fn unsigned_number(value: Option<&Value>) -> Option<u64> {
    let number = finite_number(value)?;
    if number < 0.0 || number > u64::MAX as f64 {
        return None;
    }
    Some(number.trunc() as u64)
}

fn env_text(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn expand_home(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return home.join(rest);
    }
    PathBuf::from(value)
}

#[cfg(test)]
mod link_tests;

#[cfg(test)]
#[path = "pi_replay_tests.rs"]
mod replay_tests;

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, path::Path};

    use chrono::{TimeZone, Utc};
    use tempfile::tempdir;

    use super::{aggregate_into, mapped_card, parse_line, scan_directory_into, sessions_directory};
    use super::{antigravity_events_in, PiUsageEvent};
    use crate::{
        pricing::{ModelPricing, ModelRates, PricingCatalog, PricingSupplement},
        providers::daily_usage::DailyUsageAccumulator,
        storage::Storage,
    };

    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 12, 12, 0, 0).unwrap()
    }

    fn line(id: &str, provider: &str, model: &str, cost: &str) -> String {
        let cost = serde_json::from_str::<serde_json::Value>(cost).unwrap();
        serde_json::json!({
            "type": "message",
            "id": id,
            "timestamp": "2026-07-12T10:00:00.000Z",
            "message": {
                "role": "assistant",
                "provider": provider,
                "model": model,
                "usage": {
                    "input": 100,
                    "output": 50,
                    "cacheRead": 10,
                    "cacheWrite": 30,
                    "cacheWrite1h": 12,
                    "totalTokens": 202,
                    "cost": {"total": cost}
                }
            }
        })
        .to_string()
    }

    fn pricing() -> ModelPricing {
        ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("priced-model".into(), ModelRates::new(10.0, 20.0))]),
                ..PricingCatalog::default()
            },
            PricingCatalog::default(),
        )
    }

    #[test]
    fn path_resolution_uses_session_then_config_then_default() {
        let home = Path::new("/home/tester");
        assert_eq!(
            sessions_directory(Some("~/pi-sessions"), Some("~/ignored"), home),
            home.join("pi-sessions")
        );
        assert_eq!(
            sessions_directory(None, Some("~/pi-config"), home),
            home.join("pi-config").join("sessions")
        );
        assert_eq!(
            sessions_directory(Some("  "), Some("  "), home),
            home.join(".pi").join("agent").join("sessions")
        );
    }

    #[test]
    fn parser_maps_cards_splits_cache_and_accepts_numeric_strings() {
        let event = parse_line(&line("one", "anthropic", "claude-model", "\"0.5\"")).unwrap();
        assert_eq!(event.card_id, "claude");
        assert_eq!(event.carried_cost, Some(0.5));
        assert_eq!(event.tokens.cache_write_5m, 18);
        assert_eq!(event.tokens.cache_write_1h, 12);
        assert_eq!(event.tokens.pricing_tokens().cache_write_12h, 0);
        assert_eq!(event.reported_total_tokens, 202);
        assert_eq!(
            event.tokens.pricing_tokens().speed,
            crate::pricing::RequestSpeed::Standard
        );
        assert_eq!(mapped_card("openai-codex"), Some("codex"));
        assert_eq!(mapped_card("nvidia-nim"), None);
    }

    #[test]
    fn parser_rejects_unmapped_and_non_assistant_messages() {
        assert!(parse_line(&line("one", "nvidia-nim", "model", "1")).is_none());
        let user = r#"{"type":"message","timestamp":"2026-07-12T10:00:00Z","message":{"role":"user","provider":"anthropic","usage":{}}}"#;
        assert!(parse_line(user).is_none());
    }

    #[test]
    fn carried_cost_is_exact_zero_cost_is_priced_and_unknowns_are_reported() {
        let mut priced: serde_json::Value =
            serde_json::from_str(&line("priced", "anthropic", "priced-model", "0")).unwrap();
        priced["message"]["usage"]["totalTokens"] = serde_json::json!(190);
        let events = vec![
            parse_line(&line("exact", "anthropic", "unknown-exact", "0.5")).unwrap(),
            parse_line(&priced.to_string()).unwrap(),
            parse_line(&line("unknown", "anthropic", "missing-model", "0")).unwrap(),
        ];
        let mut accumulator = DailyUsageAccumulator::default();
        assert!(aggregate_into(
            &events,
            "claude",
            chrono::NaiveDate::MIN,
            now(),
            &pricing(),
            &mut accumulator,
        ));
        let history = accumulator.build(now(), "From pi");
        let period = history.today.unwrap();
        assert_eq!(period.tokens, 594);
        assert!(period.cost_estimated);
        assert!((period.estimated_cost_usd.unwrap() - 0.502_43).abs() < 0.000_001);
        assert_eq!(period.unknown_models, ["missing-model"]);
    }

    #[test]
    fn non_codex_pi_preserves_reported_total_and_independent_cost_after_reopening() {
        use serde_json::json;

        for (input, total, cost, expected) in [
            (100, Some(999), 0.0, Some((999, None, false))),
            (100, Some(0), 0.0, Some((0, None, false))),
            (100, None, 0.0, Some((110, Some(0.0012), true))),
            (100, Some(999), 0.5, Some((999, Some(0.5), true))),
            (100, Some(0), 0.5, Some((0, Some(0.5), true))),
            (0, Some(0), 0.0, None),
        ] {
            let root = tempdir().unwrap();
            let path = root.path().join("session.jsonl");
            let copy = root.path().join("copy.jsonl");
            let database = root.path().join("usage.db");
            let mut entry = json!({
                "type": "message", "id": "synthetic-message",
                "timestamp": now().to_rfc3339(),
                "message": {
                    "role": "assistant", "provider": "anthropic", "model": "priced-model",
                    "usage": { "input": input, "output": if input == 0 { 0 } else { 10 },
                               "cacheRead": 0, "cacheWrite": 0, "cost": { "total": cost } },
                },
            });
            if let Some(total) = total {
                entry["message"]["usage"]["totalTokens"] = json!(total);
            }
            fs::write(&path, entry.to_string()).unwrap();
            fs::copy(&path, &copy).unwrap();
            for retained in [false, true] {
                if retained {
                    fs::remove_file(&path).unwrap();
                    fs::remove_file(&copy).unwrap();
                }
                let storage = Storage::open(&database).unwrap();
                let mut accumulator = DailyUsageAccumulator::default();
                assert_eq!(
                    scan_directory_into(
                        &storage,
                        root.path(),
                        now(),
                        &pricing(),
                        "claude",
                        None,
                        &mut accumulator,
                    )
                    .unwrap(),
                    expected.is_some()
                );
                let period = accumulator.build(now(), "From pi").today;
                if let Some((tokens, cost, complete)) = expected {
                    let period = period.unwrap();
                    assert_eq!(period.tokens, tokens);
                    match cost {
                        Some(cost) => {
                            assert!((period.estimated_cost_usd.unwrap() - cost).abs() < 1e-12);
                        }
                        None => assert_eq!(period.estimated_cost_usd, None),
                    }
                    assert_eq!(period.estimate_complete, complete);
                    assert!(period.unknown_models.is_empty());
                } else {
                    assert!(period.is_none());
                }
            }
        }
    }

    #[test]
    fn non_codex_pi_retains_reported_cost_across_duplicate_scans() {
        use serde_json::json;

        let mut entry = json!({
            "type": "message", "id": "same-request",
            "timestamp": now().to_rfc3339(),
            "message": {
                "role": "assistant", "provider": "anthropic", "model": "priced-model",
                "usage": { "input": 100, "output": 10, "totalTokens": 999 },
            },
        });
        let weak = entry.to_string();
        entry["message"]["usage"]["cost"] = json!({ "total": 0.50 });
        let strong = entry.to_string();
        let pricing = pricing();

        for strong_first in [true, false] {
            let root = tempdir().unwrap();
            let database = root.path().join("usage.db");
            let first = root.path().join("a.jsonl");
            let second = root.path().join("b.jsonl");
            let (strong_path, weak_path) = if strong_first {
                (first, second)
            } else {
                (second, first)
            };
            let assert_scan = |storage: &Storage, expected_cost: Option<f64>| {
                let mut accumulator = DailyUsageAccumulator::default();
                assert!(scan_directory_into(
                    storage,
                    root.path(),
                    now(),
                    &pricing,
                    "claude",
                    Some("synthetic-account"),
                    &mut accumulator,
                )
                .unwrap());
                let period = accumulator.build(now(), "From pi").today.unwrap();
                assert_eq!(period.tokens, 999);
                assert_eq!(period.estimated_cost_usd, expected_cost);
                assert_eq!(period.estimate_complete, expected_cost.is_some());
                assert!(!period.cost_estimated);
            };

            {
                let storage = Storage::open(&database).unwrap();
                fs::write(&weak_path, &weak).unwrap();
                assert_scan(&storage, None);
                fs::write(&strong_path, &strong).unwrap();
                assert_scan(&storage, Some(0.50));
                fs::remove_file(&strong_path).unwrap();
                assert_scan(&storage, Some(0.50));
            }

            let storage = Storage::open(&database).unwrap();
            assert_scan(&storage, Some(0.50));
            fs::remove_file(&weak_path).unwrap();
            assert_scan(&storage, Some(0.50));
        }
    }

    #[test]
    fn future_dated_events_do_not_contribute_usage() {
        let mut event = parse_line(&line("future", "anthropic", "priced-model", "0.5")).unwrap();
        event.timestamp = now() + chrono::Duration::seconds(1);
        let mut accumulator = DailyUsageAccumulator::default();

        assert!(!aggregate_into(
            &[event],
            "claude",
            chrono::NaiveDate::MIN,
            now(),
            &pricing(),
            &mut accumulator,
        ));
        assert!(accumulator.build(now(), "From pi").today.is_none());
    }

    #[test]
    fn source_scan_keeps_first_calendar_midnight_but_not_the_previous_day() {
        let today = now().with_timezone(&chrono::Local).date_naive();
        let first = today.checked_sub_days(chrono::Days::new(29)).unwrap();
        let midnight = chrono::Local
            .from_local_datetime(&first.and_hms_opt(0, 0, 0).unwrap())
            .single()
            .unwrap()
            .to_utc();
        let content = [midnight - chrono::Duration::seconds(1), midnight, now()]
            .into_iter()
            .enumerate()
            .map(|(index, timestamp)| {
                let mut value: serde_json::Value = serde_json::from_str(&line(
                    &index.to_string(),
                    "anthropic",
                    "priced-model",
                    "0.5",
                ))
                .unwrap();
                value["timestamp"] = serde_json::json!(timestamp.to_rfc3339());
                value.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let directory = tempdir().unwrap();
        fs::write(directory.path().join("session.jsonl"), content).unwrap();
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let mut accumulator = DailyUsageAccumulator::default();
        assert!(scan_directory_into(
            &storage,
            directory.path(),
            now(),
            &pricing(),
            "claude",
            None,
            &mut accumulator
        )
        .unwrap());
        let history = accumulator.build(now(), "pi");
        assert_eq!(history.today.unwrap().tokens, 202);
        let period = history.last_30_days.unwrap();
        assert_eq!(period.tokens, 404);
        assert_eq!(period.estimated_cost_usd, Some(1.0));
        assert_eq!(history.daily.last().unwrap().date, first.to_string());
    }

    #[test]
    fn recursive_scan_uses_cache_and_folds_only_the_requested_card() {
        let directory = tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let log = sessions.join("project").join("session.jsonl");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let mut codex = serde_json::from_str::<serde_json::Value>(&line(
            "codex",
            "openai-codex",
            "priced-model",
            "0.25",
        ))
        .unwrap();
        codex["message"]["serviceTier"] = serde_json::json!("default");
        codex["message"]["usage"]["totalTokens"] = serde_json::json!(190);
        fs::write(
            &log,
            [
                line("claude", "anthropic", "claude-model", "0.5"),
                codex.to_string(),
            ]
            .join("\n"),
        )
        .unwrap();
        let copied = sessions.join("project/fork.jsonl");
        fs::copy(&log, &copied).unwrap();
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let mut accumulator = DailyUsageAccumulator::default();

        assert!(scan_directory_into(
            &storage,
            &sessions,
            now(),
            &pricing(),
            "claude",
            None,
            &mut accumulator,
        )
        .unwrap());
        let history = accumulator.build(now(), "From pi");
        assert_eq!(history.today.unwrap().tokens, 202);

        let mut second = DailyUsageAccumulator::default();
        assert!(scan_directory_into(
            &storage,
            &sessions,
            now(),
            &pricing(),
            "codex",
            None,
            &mut second,
        )
        .unwrap());
        let period = second.build(now(), "From pi").today.unwrap();
        assert_eq!(period.tokens, 190);
        assert!((period.estimated_cost_usd.unwrap() - 0.002_43).abs() < 0.000_001);
        fs::remove_file(log).unwrap();
        fs::remove_file(copied).unwrap();
        for card in ["claude", "codex"] {
            let mut retained = DailyUsageAccumulator::default();
            assert!(scan_directory_into(
                &storage,
                &sessions,
                now(),
                &pricing(),
                card,
                None,
                &mut retained
            )
            .unwrap());
            assert_eq!(
                retained.build(now(), "From pi").today.unwrap().tokens,
                if card == "codex" { 190 } else { 202 }
            );
        }
    }

    #[test]
    fn conflicting_pi_splits_remain_unpriced_after_one_copy_disappears() {
        use serde_json::json;

        let root = tempdir().unwrap();
        let db = root.path().join("usage.db");
        let a = root.path().join("a.jsonl");
        let b = root.path().join("b.jsonl");
        let mut entry = json!({
            "type":"message", "id":"same-request", "timestamp":now(),
            "message":{"role":"assistant","provider":"google-antigravity","model":"gemini-4-neon",
                "usage":{"input":100,"output":10,"cacheRead":20,"cacheWrite":0,"totalTokens":130}}
        });
        fs::write(&a, entry.to_string()).unwrap();
        entry["message"]["usage"]["input"] = json!(90);
        entry["message"]["usage"]["output"] = json!(20);
        fs::write(&b, entry.to_string()).unwrap();
        for remove_first in [false, true] {
            if remove_first {
                fs::remove_file(&a).unwrap();
            }
            let storage = Storage::open(&db).unwrap();
            let (events, partial) =
                antigravity_events_in(&storage, &root.path().canonicalize().unwrap()).unwrap();
            assert!(!partial);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event.total, 130);
            assert_eq!(events[0].event.cache_usage, None);
            assert!(!events[0].event.pricing_complete);
        }
    }

    #[test]
    fn unreadable_pi_sources_only_sanitize_until_deletion_is_proven() {
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join("old.jsonl");
        let storage = Storage::open(&root.join("usage.db")).unwrap();
        let mut old = parse_line(&line(
            "private-id",
            "google-antigravity",
            "gemini-4-private-model",
            "5",
        ))
        .unwrap();
        old.session_id = Some("private-session".into());
        let key = old.event_key().unwrap();
        let cached = serde_json::json!({"schema_version":5,"events":[old]});
        storage
            .save_log_events("pi", &path, 2, 3, &cached.to_string())
            .unwrap();
        fs::write(&path, [0xff]).unwrap();
        for _ in 0..2 {
            let (events, partial) = antigravity_events_in(&storage, &root).unwrap();
            assert!(events.is_empty() && partial);
            assert!(!storage.has_usage_events("pi", "", 1).unwrap());
            let cache = storage.load_log_events("pi", &path, 2, 3).unwrap().unwrap();
            assert!(!cache.contains("private-"));
            assert!(cache.contains(&key));
        }
        fs::remove_file(&path).unwrap();
        let (events, partial) = antigravity_events_in(&storage, &root).unwrap();
        assert!(!partial);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.total, 202);
        assert!(events[0].event.model.is_empty());
        assert!(storage
            .load_log_events("pi", &path, 2, 3)
            .unwrap()
            .is_none());
    }

    #[test]
    fn live_pi_replacements_never_inherit_shared_cache_facts_or_receipts() {
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join("session.jsonl");
        let db = root.join("usage.db");
        let storage = Storage::open(&db).unwrap();
        let record = |id: &str, model: &str| line(id, "google-antigravity", model, "999");
        let original = record("first", "gemini-3-flash");
        let replacement = record("other", "gemini-4-argon");
        assert_eq!(original.len(), replacement.len());
        fs::write(&path, &original).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let stamp = super::log_usage::LogFileFingerprint::from_metadata(&metadata).unwrap();
        let (first, partial) = antigravity_events_in(&storage, &root).unwrap();
        assert!(!partial);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].event.model, "gemini-3-flash");

        // Keep the original object alive so a filesystem cannot recycle its identity.
        fs::rename(&path, root.join("old.txt")).unwrap();
        fs::write(&path, &replacement).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(metadata.modified().unwrap())
            .unwrap();
        assert_eq!(
            super::log_usage::LogFileFingerprint::from_metadata(&fs::metadata(&path).unwrap()),
            Some(stamp)
        );
        let mut stale = parse_line(&record("private-stale", "gemini-4-private-name")).unwrap();
        stale.session_id = Some("private-session".into());
        let other = parse_line(&line("claude-entry", "anthropic", "different-card", "1")).unwrap();
        let cache = serde_json::json!({"schema_version":5,"events":[stale,other]});
        // Insert before the replacement's first scan, again after a receipt exists,
        // then with an outdated fingerprint after another append.
        for expected in [2, 2, 3] {
            if expected == 3 {
                fs::write(
                    &path,
                    format!("{replacement}\n{}", record("third", "gemini-4-neon")),
                )
                .unwrap();
            }
            storage
                .save_log_events(
                    "pi",
                    &path,
                    stamp.size,
                    stamp.modified_nanos,
                    &cache.to_string(),
                )
                .unwrap();
            let (events, partial) = antigravity_events_in(&storage, &root).unwrap();
            assert!(!partial);
            assert_eq!(events.len(), expected);
            assert!(events
                .iter()
                .any(|item| item.event.model == "gemini-4-argon"));
            assert!(events.iter().all(|item| !item.event.model.is_empty()));
            let retained = storage
                .load_log_events("pi", &path, stamp.size, stamp.modified_nanos)
                .unwrap()
                .unwrap();
            let retained: serde_json::Value = serde_json::from_str(&retained).unwrap();
            assert_eq!(retained["events"], serde_json::json!([cache["events"][1]]));
        }
        fs::remove_file(&path).unwrap();
        drop(storage);
        let (events, partial) = antigravity_events_in(&Storage::open(&db).unwrap(), &root).unwrap();
        assert!(!partial);
        assert_eq!(events.len(), 3);
        assert!(events
            .iter()
            .any(|item| item.event.model == "gemini-4-neon"));
    }

    #[test]
    fn live_and_deleted_pi_sources_redact_before_the_first_ledger_write() {
        use serde_json::json;
        for live in [true, false] {
            let temp = tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let sessions = root.join("sessions");
            fs::create_dir(&sessions).unwrap();
            let path = sessions.join("legacy.jsonl");
            fs::write(
                &path,
                line(
                    "private-id",
                    "google-antigravity",
                    "gemini-4-private-name",
                    "999",
                ),
            )
            .unwrap();
            let stamp =
                super::log_usage::LogFileFingerprint::from_metadata(&fs::metadata(&path).unwrap())
                    .unwrap();
            let mut old = parse_line(&line(
                "private-id",
                "google-antigravity",
                "gemini-4-private-name",
                "999",
            ))
            .unwrap();
            old.session_id = Some("private-session".into());
            let old_key = old.event_key().unwrap();
            let other =
                parse_line(&line("other-card-id", "anthropic", "other-model", "0.25")).unwrap();
            let mut cache = json!({"schema_version":5, "events":[old,other]});
            cache["events"][1]["unrecognized_evidence"] = json!(17);
            let db = root.join("usage.db");
            let storage = Storage::open(&db).unwrap();
            storage
                .save_log_events(
                    "pi",
                    &path,
                    stamp.size,
                    stamp.modified_nanos,
                    &cache.to_string(),
                )
                .unwrap();
            if !live {
                fs::remove_file(&path).unwrap();
                // A different card can refresh before the Antigravity migration.
                super::retained_events(&storage, &sessions, "claude", None).unwrap();
            }
            let (events, incomplete) = antigravity_events_in(&storage, &sessions).unwrap();
            assert!(!incomplete);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event.total, 202);
            assert!(!events[0].event.pricing_complete);
            assert!(events[0].event.model.is_empty());
            let raw = storage
                .load_usage_events::<serde_json::Value>("pi", "", 1)
                .unwrap();
            let fact = raw
                .iter()
                .find(|event| event["card_id"] == "antigravity")
                .unwrap();
            assert_eq!(fact["antigravity_key"], old_key);
            assert!(!fact.to_string().contains("private-"));
            let cached = storage
                .load_log_events("pi", &path, stamp.size, stamp.modified_nanos)
                .unwrap()
                .unwrap();
            assert!(!cached.contains("private-"));
            let envelope: serde_json::Value = serde_json::from_str(&cached).unwrap();
            assert!(envelope["events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event == &cache["events"][1]));
            // A stale migration racing another card cannot overwrite the new cache.
            storage
                .replace_log_cache_payload("pi", &path, &cache.to_string(), "{}")
                .unwrap();
            let (retained, _) =
                super::retained_events(&storage, &sessions, "claude", None).unwrap();
            assert!(retained
                .iter()
                .any(|event| event.card_id == "claude" && event.carried_cost == Some(0.25)));
            drop(storage);
            let (replay, _) =
                antigravity_events_in(&Storage::open(&db).unwrap(), &sessions).unwrap();
            assert_eq!(replay.len(), 1);
            assert_eq!(replay[0].event.total, 202);
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn antigravity_pi_rejects_directory_links_hardlinks_and_untrusted_cache_recovery() {
        #[cfg(windows)]
        use crate::providers::antigravity::statusline::junction;
        #[cfg(unix)]
        fn junction(real: &Path, link: &Path) {
            std::os::unix::fs::symlink(real, link).unwrap();
        }

        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let outside = root.join("outside");
        let sessions = root.join("sessions");
        let nested = outside.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&sessions).unwrap();
        let linked = sessions.join("redirect");
        junction(&outside, &linked);
        let data = line("not-allowed", "google-antigravity", "gemini-4-neon", "99");
        let external = nested.join("real.jsonl");
        fs::write(&external, &data).unwrap();
        fs::hard_link(&external, sessions.join("hard.jsonl")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, sessions.join("file.jsonl")).unwrap();
        let storage = Storage::open(&root.join("usage.db")).unwrap();
        let cache = serde_json::json!({"schema_version":5,"events":[parse_line(&data).unwrap()]});
        for path in [
            outside.join("lost.jsonl"),
            linked.join("lost.jsonl"),
            linked.join("nested").join("lost.jsonl"),
        ] {
            storage
                .save_log_events("pi", &path, 1, 2, &cache.to_string())
                .unwrap();
        }
        for path in [linked.clone(), linked.join("nested"), sessions.clone()] {
            let (events, partial) = antigravity_events_in(&storage, &path).unwrap();
            assert!(partial);
            assert!(events.is_empty());
            assert!(!storage.has_usage_events("pi", "", 1).unwrap());
        }
        let project = sessions.join("项目");
        fs::create_dir(&project).unwrap();
        fs::write(
            project.join("good.jsonl"),
            line("allowed", "google-antigravity", "gemini-4-carbon", "0"),
        )
        .unwrap();
        let (events, partial) = antigravity_events_in(&storage, &sessions).unwrap();
        assert!(partial);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.model, "gemini-4-carbon");
    }

    #[test]
    fn guarded_pi_reads_the_pinned_file_and_refuses_oversize_and_incomplete_counters() {
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join("session.jsonl");
        let storage = Storage::open(&root.join("usage.db")).unwrap();
        let record = |model: &str| {
            serde_json::json!({
            "type":"message", "id":"same-id", "timestamp":now(),
            "message":{"role":"assistant","provider":"google-antigravity","model":model,
                "usage":{"input":80,"output":20,"cacheRead":0,"totalTokens":100,"cost":{"total":800}}}
        }).to_string()
        };
        fs::write(&path, record("gemini-4-neon")).unwrap();
        let checked = super::LocalDirectory::open(&root)
            .unwrap()
            .file("session.jsonl")
            .unwrap();
        let stamp = super::log_usage::guarded_fingerprint(&checked).unwrap();
        fs::rename(&path, root.join("old.txt")).unwrap();
        fs::write(&path, record("gemini-4-argon")).unwrap();
        let pinned = super::log_usage::read_guarded_log(&checked, stamp).unwrap();
        assert_eq!(
            super::parse_antigravity(&pinned, 1).0[0].model,
            "gemini-4-neon"
        );
        let oversized = root.join("large.jsonl");
        fs::write(&oversized, record("gemini-4-carbon")).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(oversized)
            .unwrap()
            .set_len(super::MAX_FILE_BYTES + 1)
            .unwrap();
        let (events, partial) = antigravity_events_in(&storage, &root).unwrap();
        assert!(partial);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.model, "gemini-4-argon");
        assert_eq!(events[0].event.total, 100);
        assert!(!events[0].event.pricing_complete);
    }

    #[test]
    fn antigravity_reuses_pi_v5_keys_and_filters_the_shared_ledger_after_reopening() {
        use serde_json::json;

        let root = tempdir().unwrap();
        let db = root.path().join("usage.db");
        let path = root.path().join("pi.jsonl");
        let copy = root.path().join("copy.jsonl");
        let mut entry = json!({
            "type":"message", "id":"private-message-id", "timestamp":now(),
            "message":{"role":"assistant","provider":"google-antigravity","model":"gemini-4-neon",
                "content":"private-prompt",
                "usage":{"input":100,"output":10,"cacheRead":20,"cacheWrite":0,
                         "totalTokens":130,"cost":{"total":999}}}
        });
        let mut lines = vec![
            line("other", "anthropic", "unrelated-model", "0.5"),
            line("ignored", "google", "gemini-4-neon", "1"),
            line("ignored", "google-gemini-cli", "gemini-4-neon", "1"),
            entry.to_string(),
        ];
        let storage = Storage::open(&db).unwrap();
        // Legacy v5 retained fact, same request as the copies on disk.
        let prior = parse_line(&entry.to_string()).unwrap();
        storage
            .record_usage_events("pi", "", 1, &[prior], PiUsageEvent::event_key)
            .unwrap();
        entry["id"] = json!("private-second-id");
        entry["message"]["model"] = json!("https://private-host/secret");
        entry["message"]["usage"]["totalTokens"] = json!(137);
        lines.push(entry.to_string());
        entry.as_object_mut().unwrap().remove("id");
        entry["message"]["model"] = json!("gemini-4-neon");
        entry["message"]["usage"]["totalTokens"] = json!(130);
        lines.push(entry.to_string());
        fs::write(&path, lines.join("\n")).unwrap();
        fs::copy(&path, &copy).unwrap();
        super::retained_events(&storage, root.path(), "claude", None).unwrap();
        let check = |storage: &Storage| {
            let (events, partial) =
                antigravity_events_in(storage, &root.path().canonicalize().unwrap()).unwrap();
            assert!(!partial);
            assert_eq!(events.len(), 3);
            let priced = &events
                .iter()
                .find(|item| item.event.pricing_complete)
                .unwrap()
                .event;
            assert_eq!(priced.total, 130);
            assert_eq!(priced.cache_usage, Some((20, 120)));
            assert_eq!(priced.source, "pi");
            assert!(events.iter().any(|item| item.event.model.is_empty()
                && !item.event.pricing_complete
                && item.event.total == 137));
            assert!(events
                .iter()
                .any(|item| item.event.total == 130 && !item.event.pricing_complete));
            let rows = storage
                .load_usage_events::<PiUsageEvent>("pi", "", 1)
                .unwrap();
            assert!(rows.iter().any(|event| event.card_id == "claude"));
            assert!(!serde_json::to_string(&rows).unwrap().contains("private-"));
        };
        check(&storage);
        drop(storage);
        fs::remove_file(path).unwrap();
        fs::remove_file(copy).unwrap();
        check(&Storage::open(&db).unwrap());
    }

    #[test]
    fn one_pi_snapshot_feeds_both_daily_prices_and_unmetered_activity() {
        use serde_json::{json, Value};
        let dir = tempdir().unwrap();
        let db = Storage::open(&dir.path().join("usage.db")).unwrap();
        let at = now().timestamp_millis() - 5000;
        let mut call: Value =
            serde_json::from_str(&line("entry", "openai-codex", "gpt-6-sol", "123")).unwrap();
        call["timestamp"] = json!(now().to_rfc3339());
        call["message"]["timestamp"] = json!(at + 4000);
        call["message"]["serviceTier"] = json!("priority");
        call["message"]["usage"]["cacheWrite12h"] = json!(10);
        call["message"]["usage"]["totalTokens"] = json!(190);
        let mut zero = call.clone();
        zero["id"] = json!("zero");
        zero["timestamp"] = json!(at + 4000);
        zero["message"]["usage"] = json!({"totalTokens":0});
        let auxiliary = json!({"type":"model_usage","id":"summary","timestamp":at+1000,
            "purpose":"memory","provider":"openai-codex","model":"other","usage":{"input":100}});
        let foreign = line("other", "anthropic", "other-model", "1");
        let file = dir.path().join("file.jsonl");
        fs::write(&file, format!("{auxiliary}\n{zero}\n{foreign}\n{call}")).unwrap();
        let duplicate = dir.path().join("fork.jsonl");
        fs::copy(&file, &duplicate).unwrap();
        let mut snapshot = super::retain_codex_in(&db, dir.path(), Some("owner"), None).unwrap();
        fs::remove_file(file).unwrap();
        fs::remove_file(duplicate).unwrap();
        assert!(snapshot.evidence.complete);
        snapshot.evidence.activity.sort_unstable();
        assert_eq!(
            snapshot.evidence.activity,
            [
                (at + 1000, at + 1000),
                (at + 4000, at + 4000),
                (at + 4000, at + 5000)
            ]
        );
        let mut pricing = crate::pricing::test_bundled_pricing();
        for (credits, expected) in [(false, 0.001_640), (true, 0.001_524)] {
            pricing.codex_credit_mode = credits;
            let mut daily = DailyUsageAccumulator::default();
            assert!(snapshot.aggregate_into(now(), &pricing, &mut daily));
            let period = daily.build(now(), "pi").today.unwrap();
            assert_eq!(period.tokens, 190);
            assert!((period.estimated_cost_usd.unwrap() - expected).abs() < 1e-12);
        }
        let other = super::retain_codex_in(&db, dir.path(), Some("other"), None).unwrap();
        assert!(other.evidence.activity.is_empty());
    }

    #[test]
    fn pi_assumed_timezone_preserves_usage_but_never_proves_silence() {
        let dir = tempdir().unwrap();
        let db = Storage::open(&dir.path().join("usage.db")).unwrap();
        let mut entry: serde_json::Value =
            serde_json::from_str(&line("request", "openai-codex", "gpt-6-sol", "0")).unwrap();
        entry["timestamp"] = "2026-07-12T10:00:00".into();
        fs::write(dir.path().join("pi.jsonl"), entry.to_string()).unwrap();
        for _ in 0..2 {
            let pi = super::retain_codex_in(&db, dir.path(), Some("owner"), None).unwrap();
            assert!(!pi.evidence.complete);
            let mut daily = DailyUsageAccumulator::default();
            assert!(pi.aggregate_into(now(), &pricing(), &mut daily));
            assert_eq!(daily.build(now(), "pi").last_30_days.unwrap().tokens, 202);
        }
    }

    #[test]
    fn open_turn_bad_timestamp_and_unreadable_pi_source_cannot_prove_silence() {
        use serde_json::json;
        let dir = tempdir().unwrap();
        let db = Storage::open(&dir.path().join("usage.db")).unwrap();
        let path = dir.path().join("file.jsonl");
        let scan = || {
            super::retain_codex_in(&db, dir.path(), Some("owner"), None)
                .unwrap()
                .evidence
        };
        let at = 1783864800000_i64;
        fs::write(
            &path,
            json!({"type":"message","timestamp":at,
            "message":{"role":"assistant","provider":"openai-codex"}})
            .to_string(),
        )
        .unwrap();
        for _ in 0..2 {
            let open = scan();
            assert!(!open.complete);
            assert_eq!(open.activity, [(at, i64::MAX)]);
        }
        fs::write(
            &path,
            json!({"type":"message","timestamp":"not-a-time",
            "message":{"role":"assistant","provider":"openai-codex","usage":{"input":1}}})
            .to_string(),
        )
        .unwrap();
        assert!(!scan().complete);
        fs::write(&path, [0xff]).unwrap();
        assert!(!scan().complete);
        fs::remove_file(path).unwrap();
        assert!(scan().complete);
        assert!(
            !super::retain_codex_in(&db, dir.path(), None, None)
                .unwrap()
                .evidence
                .complete
        );
    }

    #[test]
    fn codex_pi_uses_explicit_speed_and_keeps_all_conflicting_totals_unpriced() {
        use serde_json::{json, Value};

        let mut known =
            serde_json::from_str::<Value>(&line("known", "openai-codex", "gpt-6-sol", "123"))
                .unwrap();
        known["message"]["serviceTier"] = json!("priority");
        known["message"]["usage"]["cacheWrite12h"] = json!(10);
        known["message"]["usage"]["totalTokens"] = json!(190);
        let mut unknown = known.clone();
        unknown["message"]
            .as_object_mut()
            .unwrap()
            .remove("serviceTier");
        let mut tier_conflict = known.clone();
        tier_conflict["message"]["service_tier"] = json!("standard");
        let mut total_conflict = known.clone();
        total_conflict["message"]["usage"]["totalTokens"] = json!(202);
        let mut zero_conflict = known.clone();
        zero_conflict["message"]["usage"]["totalTokens"] = json!(0);
        let events = [known, unknown, tier_conflict, total_conflict, zero_conflict]
            .map(|entry| parse_line(&entry.to_string()).unwrap());
        let mut pricing = crate::pricing::test_bundled_pricing();
        for (credits, expected) in [(false, 0.001_640), (true, 0.001_524)] {
            pricing.codex_credit_mode = credits;
            let mut accumulator = DailyUsageAccumulator::default();
            aggregate_into(
                &events,
                "codex",
                chrono::NaiveDate::MIN,
                now(),
                &pricing,
                &mut accumulator,
            );
            let usage = accumulator.build(now(), "From pi").today.unwrap();
            assert_eq!(usage.tokens, 772);
            assert!(!usage.estimate_complete);
            assert!(usage.unknown_models.is_empty());
            assert!((usage.estimated_cost_usd.unwrap() - expected).abs() < 1e-12);
        }
    }
}
