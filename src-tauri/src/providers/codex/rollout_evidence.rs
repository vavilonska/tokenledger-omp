use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    discover_rollouts, parse_rollout_with_proof, usage_event_key, LogCacheError, Storage,
    TokenEvent, LOG_CACHE_SCHEMA_VERSION, OLDEST_RECOVERABLE_LOG_SCHEMA,
};
use crate::providers::{
    codex::observations::{Evidence, Point, STALE_OPEN_MS},
    log_usage::{guarded_file_stamp, guarded_fingerprint, read_guarded_log, LogFileFingerprint},
};

#[path = "compressed_rollout.rs"]
mod compressed_rollout;
#[path = "rollout_upgrade.rs"]
mod upgrade;

const PROVIDER: &str = "codex";
const WEEK_MINUTES: i64 = 10_080;

// A rollout may outlive several sign-ins. A parser cache stamp proves only
// which scan produced it; it cannot establish the owner of an individual row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Unknown,
    Matching,
    Foreign,
}

impl Owner {
    fn check(mut self, value: &Value, expected: Option<&str>) -> Self {
        for key in [
            "account_id",
            "chatgpt_account_id",
            "accountId",
            "chatgptAccountId",
            "creator_account_id",
            "creatorAccountId",
        ] {
            let Some(id) = value.get(key).filter(|v| !v.is_null()) else {
                continue;
            };
            match id.as_str().map(str::trim) {
                Some(id) if !id.is_empty() && Some(id) == expected => {
                    if self == Self::Unknown {
                        self = Self::Matching;
                    }
                }
                _ => return Self::Foreign,
            }
        }
        self
    }
}

struct OpenTurn {
    since: i64,
    digest: Option<String>,
    last_claim: Option<i64>,
}

pub(super) struct Capture<'a> {
    expected: Option<&'a str>,
    session: Owner,
    turn: Owner,
    session_id: Option<String>,
    open: HashMap<String, OpenTurn>,
    anonymous_times: HashSet<DateTime<Utc>>,
    attributable: bool,
    saw_owner: bool,
    claims: Claims,
    evidence: Evidence,
}

impl<'a> Capture<'a> {
    pub(super) fn new(expected: Option<&'a str>) -> Self {
        Self {
            expected,
            session: Owner::Unknown,
            turn: Owner::Unknown,
            session_id: None,
            open: HashMap::new(),
            anonymous_times: HashSet::new(),
            attributable: false,
            saw_owner: false,
            claims: Claims::default(),
            evidence: Evidence {
                complete: expected.is_some(),
                ..Evidence::default()
            },
        }
    }

    pub(super) fn incomplete(&mut self) {
        self.evidence.complete = false;
    }

    pub(super) fn session(&mut self, object: &Value) {
        let session = object["payload"]["id"]
            .as_str()
            .filter(|id| !id.trim().is_empty());
        if session != self.session_id.as_deref() {
            self.anonymous_times.clear();
        }
        if session != self.session_id.as_deref() && !self.open.is_empty() {
            // A later session cannot complete a previous session's request.
            self.incomplete();
            self.evidence
                .activity
                .extend(self.open.drain().map(|(_, turn)| (turn.since, i64::MAX)));
        }
        self.session_id = session.map(str::to_owned);
        self.session = Owner::Unknown
            .check(object, self.expected)
            .check(&object["payload"], self.expected);
        self.turn = self.session;
        if !object["payload"].is_object() {
            self.incomplete();
        }
    }

    pub(super) fn context(&mut self, object: &Value) {
        self.turn = self
            .turn
            .check(object, self.expected)
            .check(&object["payload"], self.expected);
        if !object["payload"].is_object() || self.turn == Owner::Foreign {
            self.incomplete();
        }
    }

    pub(super) fn check_anonymous_time(&mut self, timestamp: DateTime<Utc>) {
        // A session + timestamp cannot distinguish identical simultaneous calls.
        if self.attributable && !self.anonymous_times.insert(timestamp) {
            let at = timestamp.timestamp_millis();
            self.evidence.conflicts.push((at, at));
        }
    }

    // One assertion per copy, independent of the first-owner usage journal.
    // Compare logical turns before path-binding the completion credentials.
    pub(super) fn record(&mut self, event: &TokenEvent, payload: &Value, object: &Value) {
        if !self.attributable {
            return;
        }
        let Some(key) = &event.source_id else {
            self.incomplete();
            return;
        };
        let at = event.timestamp.timestamp_millis();
        let explicit = payload["turn_id"]
            .as_str()
            .or_else(|| object["turn_id"].as_str())
            .filter(|id| !id.trim().is_empty());
        let active = match explicit {
            Some(id) => self.open.get_mut(id),
            None if self.open.len() == 1 => self.open.values_mut().next(),
            None => None,
        };
        let turn = active
            .as_deref()
            .and_then(|open| open.digest.clone())
            .or_else(|| {
                let session = self.session_id.as_deref()?;
                Some(
                    usage_event_key(&("codex-turn", session, explicit?))
                        .expect("string identifiers are serializable"),
                )
            });
        let started = active
            .filter(|open| open.since <= at && open.digest.is_some())
            .map(|open| {
                open.last_claim = Some(open.last_claim.map_or(at, |last| last.max(at)));
                open.since
            });
        self.claims.records.push(Claim {
            key: key.clone(),
            proof: Proof {
                at,
                digest: usage_event_key(event).expect("token usage is serializable"),
                turn,
                started,
                complete_total: event.usage_complete.then_some(event.total),
                ambiguous_total: false,
            },
        });
    }

    // Only attributable, source-backed corrections may supersede a veto
    // retained under a disappeared pre-compression path.
    pub(super) fn corrected(&mut self, index: usize, placeholder: Option<DateTime<Utc>>) {
        if self.attributable {
            self.claims.corrections.push((index, placeholder));
        }
    }

    pub(super) fn withdraw_price(&mut self, event: &mut TokenEvent) {
        event.usage_complete = false;
        event.cache_usage = None;
        if let Some(claim) = self.claims.records.iter_mut().rev().find(|claim| {
            Some(&claim.key) == event.source_id.as_ref()
                && claim.proof.at == event.timestamp.timestamp_millis()
        }) {
            claim.proof.digest = usage_event_key(event).expect("token usage is serializable");
            claim.proof.complete_total = None;
        }
    }

    pub(super) fn uncertain_activity(&mut self, timestamp: DateTime<Utc>) {
        self.incomplete();
        self.disputed(timestamp);
    }

    pub(super) fn disputed(&mut self, timestamp: DateTime<Utc>) {
        if self.attributable {
            let at = timestamp.timestamp_millis();
            self.evidence.conflicts.push((at, at));
        }
    }

    pub(super) fn activity(&mut self, timestamp: DateTime<Utc>) {
        let at = timestamp.timestamp_millis();
        self.evidence.activity.push((at, at));
    }

    // Called only on the live side of the child-replay boundary, before the
    // cumulative-token duplicate filter. Rate-only rows are not paid calls.
    pub(super) fn observe(
        &mut self,
        object: &Value,
        payload: &Value,
        timestamp: Option<DateTime<Utc>>,
        current_model: Option<&str>,
    ) -> bool {
        self.attributable = false;
        let kind = payload["type"].as_str();
        let limits = payload.get("rate_limits").filter(|v| !v.is_null());
        let start = matches!(kind, Some("task_started" | "turn_started"));
        let end = matches!(
            kind,
            Some(
                "task_complete"
                    | "task_completed"
                    | "task_aborted"
                    | "turn_aborted"
                    | "turn_complete"
                    | "turn_completed"
            )
        );
        if kind.is_none() {
            self.incomplete();
        }
        if !start && !end && kind != Some("token_count") && limits.is_none() {
            return false;
        }
        let mut owner = self
            .turn
            .check(object, self.expected)
            .check(payload, self.expected)
            .check(&payload["info"], self.expected);
        if start {
            self.turn = owner;
        } else if end {
            self.turn = self.session;
        }
        if let Some(limits) = limits {
            owner = owner
                .check(limits, self.expected)
                .check(&limits["primary"], self.expected)
                .check(&limits["secondary"], self.expected);
        }
        if owner == Owner::Foreign || (owner == Owner::Unknown && self.session_id.is_none()) {
            self.incomplete();
        }
        if owner == Owner::Foreign {
            return false;
        }
        // parse_log_timestamp preserves legacy UTC defaults for usage only.
        // Never use an inferred timezone to establish silence or a quota sample.
        let explicit_zone = object["timestamp"].as_str().is_some_and(|raw| {
            let raw = raw.trim();
            raw.ends_with(['Z', 'z'])
                || raw.ends_with(" UTC")
                || raw.get(19..).is_some_and(|tail| tail.contains(['+', '-']))
        });
        let Some(timestamp) = timestamp.filter(|_| explicit_zone) else {
            self.incomplete();
            return true;
        };
        self.attributable = owner == Owner::Matching;
        let at = timestamp.timestamp_millis();
        self.saw_owner |= self.attributable;
        if !self.attributable {
            // Include rate-only rows too: the last paid request need not
            // be the last time at which the account was unknown.
            let span = self.claims.unattributed.get_or_insert((at, at));
            span.0 = span.0.min(at);
            span.1 = span.1.max(at);
        }
        if start || end {
            let id = payload["turn_id"].as_str().unwrap_or_default();
            if start {
                // The recorder can flush a task well after it actually started.
                let since = match payload.get("started_at") {
                    Some(value) => match value.as_f64() {
                        Some(seconds) if seconds > 0.0 && seconds * 1000.0 <= at as f64 => {
                            (seconds * 1000.0) as i64
                        }
                        _ => {
                            self.incomplete();
                            at
                        }
                    },
                    None => at,
                };
                if let Some((first, _)) = &mut self.claims.unattributed {
                    *first = (*first).min(since);
                }
                if let Some(previous) = self.open.get_mut(id) {
                    previous.since = previous.since.min(since);
                    previous.digest = None;
                    self.incomplete();
                } else {
                    let digest = self
                        .session_id
                        .as_deref()
                        .filter(|_| owner == Owner::Matching && !id.trim().is_empty())
                        .map(|session| {
                            usage_event_key(&("codex-turn", session, id))
                                .expect("string identifiers are serializable")
                        });
                    self.open.insert(
                        id.to_owned(),
                        OpenTurn {
                            since,
                            digest,
                            last_claim: None,
                        },
                    );
                }
            } else if self.open.get(id).is_some_and(|turn| turn.since <= at) {
                let OpenTurn { since, digest, .. } = self.open.remove(id).expect("turn was open");
                self.evidence.activity.push((since, at));
                if let Some(digest) = digest.filter(|_| owner == Owner::Matching) {
                    self.evidence.links.push((since, at, digest));
                }
            } else {
                self.incomplete();
                self.activity(timestamp);
            }
        }
        if let Some(limits) = limits.filter(|_| owner == Owner::Matching) {
            let model = super::model_label(Some(payload))
                .or_else(|| super::model_label(payload.get("info")))
                .or(current_model);
            if !model.is_some_and(|m| {
                m.as_bytes()
                    .windows(5)
                    .any(|part| part.eq_ignore_ascii_case(b"spark"))
            }) && main_limit(limits)
            {
                for window in [&limits["primary"], &limits["secondary"]] {
                    if let Some(point) = weekly_point(window, at) {
                        self.evidence.points.push(point);
                    }
                }
            }
        }
        true
    }

    pub(super) fn replay(&mut self, timestamp: DateTime<Utc>, source: Option<String>) {
        if let Some(key) = source {
            self.claims
                .replays
                .push((timestamp.timestamp_millis(), key));
        }
    }

    pub(super) fn finish(mut self) -> (Evidence, Claims) {
        if let Some((first, mut last)) = self.claims.unattributed.take() {
            // Only a fully parsed, consistently unbound session is localizable.
            // Keep the parser verdict negative: an archive can bound this loss,
            // never supply account ownership or a completion credential.
            if self.evidence.complete && !self.saw_owner && first > 0 {
                if !self.open.is_empty() {
                    last = last.saturating_add(STALE_OPEN_MS);
                }
                self.claims.unattributed = Some((first, last));
            }
            self.incomplete();
        }
        for OpenTurn {
            since,
            digest,
            last_claim,
        } in self.open.into_values()
        {
            self.evidence.activity.push((since, i64::MAX));
            if let Some(digest) = digest {
                self.evidence.links.push((since, i64::MAX, digest));
                if let Some(last) = last_claim {
                    self.claims.open_activity.push((since, last));
                }
            }
        }
        (self.evidence, self.claims)
    }
}

fn main_limit(value: &Value) -> bool {
    ["limit_id", "limit_name", "metered_feature"]
        .iter()
        .all(|key| {
            let field = &value[*key];
            field.is_null()
                || field
                    .as_str()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("codex"))
        })
}

fn weekly_point(window: &Value, at_ms: i64) -> Option<Point> {
    if window["window_minutes"].as_i64()? != WEEK_MINUTES || !main_limit(window) {
        return None;
    }
    let reset_ms = window["resets_at"].as_i64()?.checked_mul(1000)?;
    let percent = window["used_percent"].as_f64()?;
    (at_ms > 0
        && reset_ms > at_ms
        && reset_ms <= at_ms + WEEK_MINUTES * 60_000
        && (0.0..=100.0).contains(&percent))
    .then_some(Point {
        at_ms,
        reset_ms,
        percent,
    })
}

// v11 bounds unowned archives and tracks activity within still-open turns.
// Closed complete v10 receipts contain all the evidence they need.
const BLOCK_VERSION: u8 = 11;
const DAY_MS: i64 = 86_400_000;
const GUARD_MS: i64 = 600_000;
const OPEN_DAY: i64 = i64::MAX / DAY_MS;

// A live receipt is valid only for a particular file revision. Rechecking
// just the original handle would miss a simultaneous rename over its path.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Revision {
    metadata: LogFileFingerprint,
    stamp: Option<[u8; 48]>,
}

impl Revision {
    fn read(file: &File) -> Option<Self> {
        let metadata = guarded_fingerprint(file)?;
        Some(Self {
            metadata,
            stamp: guarded_file_stamp(file, metadata),
        })
    }

    fn current(self, file: &File, path: &Path) -> bool {
        Self::read(file) == Some(self)
            && File::open(path)
                .ok()
                .and_then(|current| Self::read(&current))
                == Some(self)
    }
}

// Only this small header is visited for an unchanged archived file.
#[derive(Serialize, Deserialize)]
struct Checkpoint {
    schema_version: u8,
    identity_hash: String,
    blocks_version: u8,
    complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unattributed_until_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_proof: Option<String>,
    #[serde(default)]
    pending: bool,
    // Older `detached` only retired the open block. It did not bound the
    // outage from an incomplete receipt, so it cannot attest to settlement.
    #[serde(default)]
    settled: bool,
}

impl Checkpoint {
    fn covers(&self, before: i64) -> bool {
        self.complete || self.unattributed_until_ms.is_some_and(|end| end < before)
    }
}

#[derive(Deserialize)]
struct UnsplitCheckpoint {
    schema_version: u8,
    identity_hash: String,
    points: Vec<Point>,
    activity: Vec<(i64, i64)>,
}

#[derive(Default)]
pub(super) struct Claims {
    open_activity: Vec<(i64, i64)>,
    unattributed: Option<(i64, i64)>,
    records: Vec<Claim>,
    replays: Vec<(i64, String)>,
    corrections: Vec<(usize, Option<DateTime<Utc>>)>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Claim {
    key: String,
    proof: Proof,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Proof {
    at: i64,
    digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    complete_total: Option<u64>,
    #[serde(skip)]
    ambiguous_total: bool,
}

impl Proof {
    fn span(&self) -> (i64, i64) {
        (self.started.unwrap_or(self.at), self.at)
    }

    fn merge(&mut self, other: Self, conflicts: &mut Vec<(i64, i64)>) {
        self.ambiguous_total |= self.at != other.at
            || self
                .complete_total
                .zip(other.complete_total)
                .is_some_and(|(a, b)| a != b);
        self.complete_total = self.complete_total.or(other.complete_total);
        if self.digest != other.digest
            || self
                .turn
                .as_ref()
                .zip(other.turn.as_ref())
                .is_some_and(|(a, b)| a != b)
            || self.started.zip(other.started).is_some_and(|(a, b)| a != b)
        {
            // Do not fabricate a continuous interval between distant copies.
            conflicts.push(self.span());
            conflicts.push(other.span());
        } else {
            self.turn = self.turn.take().or(other.turn);
            self.started = self.started.or(other.started);
        }
    }
}

#[derive(Default, Serialize, Deserialize, PartialEq)]
struct Day {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    open_activity: Vec<(i64, i64)>,
    points: Vec<Point>,
    activity: Vec<(i64, i64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    links: Vec<(i64, i64, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    conflicts: Vec<(i64, i64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    claims: Vec<Claim>,
    // v1–2 carried only digests, without the durable request key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    facts: Vec<(i64, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unpriced: Vec<(i64, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replays: Vec<(i64, String)>,
}

impl Day {
    fn earliest(&self) -> i64 {
        self.points
            .iter()
            .map(|p| p.reset_ms.saturating_sub(WEEK_MINUTES * 60_000))
            .chain(self.activity.iter().map(|&(start, _)| start))
            .chain(self.conflicts.iter().map(|&(start, _)| start))
            .chain(self.claims.iter().map(|claim| claim.proof.span().0))
            .chain(self.facts.iter().map(|&(at, _)| at))
            .chain(self.unpriced.iter().map(|&(at, _)| at))
            .chain(self.replays.iter().map(|&(at, _)| at))
            .min()
            .expect("non-empty rollout day")
    }

    // A current call can share a UTC day with a protected, unchanged call.
    // Compare only the part that could affect an already sealed cycle.
    fn protected_changed(old: &str, new: &str, through: i64) -> Result<bool, serde_json::Error> {
        let prefix = |json: &str| {
            let mut day: Day = serde_json::from_str(json)?;
            day.activity.retain(|&(start, _)| start <= through);
            day.open_activity.retain(|&(start, _)| start <= through);
            day.links.retain(|(start, _, _)| *start <= through);
            day.conflicts.retain(|&(start, _)| start <= through);
            day.claims.retain(|claim| claim.proof.span().0 <= through);
            day.points
                .retain(|p| p.reset_ms.saturating_sub(WEEK_MINUTES * 60_000) <= through);
            day.facts.retain(|&(at, _)| at <= through);
            day.unpriced.retain(|&(at, _)| at <= through);
            day.replays.retain(|&(at, _)| at <= through);
            Ok::<_, serde_json::Error>(day)
        };
        Ok(prefix(old)? != prefix(new)?)
    }
}

#[derive(Deserialize)]
struct Legacy {
    schema_version: u8,
    identity_hash: Option<String>,
    events: Vec<TokenEvent>,
}

fn event_key(event: &TokenEvent) -> Result<String, serde_json::Error> {
    match &event.source_id {
        Some(id) => Ok(id.clone()),
        None => usage_event_key(&(event.timestamp, &event.model)),
    }
}

struct Scan<'a> {
    storage: &'a Storage,
    identity: &'a str,
    expected: Option<&'a str>,
    stamp: String,
    historical_before: i64,
    evidence: Evidence,
    lost_rollout: bool,
}

impl Scan<'_> {
    fn publish(
        &mut self,
        path: &Path,
        source: Result<(LogFileFingerprint, Option<String>), &str>,
        evidence: Evidence,
        claims: Claims,
        events: &[TokenEvent],
        packed_size: Option<u64>,
    ) -> Result<(), LogCacheError> {
        let mut days = BTreeMap::<i64, Day>::new();
        for point in evidence.points {
            days.entry(point.at_ms.div_euclid(DAY_MS))
                .or_default()
                .points
                .push(point);
        }
        // Key a span by its end so a request starting in a previous month
        // (including an in-flight request) is never lost at the rolling cut.
        for range in evidence.activity {
            days.entry(range.1.div_euclid(DAY_MS))
                .or_default()
                .activity
                .push(range);
        }
        if !evidence.links.is_empty() {
            // Use the canonical source path, not its mtime or size: appending
            // a completion must preserve the handle, copying the file must not.
            let source = crate::hashing::sha256_hex(path.as_os_str().as_encoded_bytes());
            for (start, end, turn) in evidence.links {
                let digest = usage_event_key(&(&source, turn))?;
                days.entry(end.div_euclid(DAY_MS))
                    .or_default()
                    .links
                    .push((start, end, digest));
            }
        }
        for range in evidence.conflicts {
            days.entry(range.1.div_euclid(DAY_MS))
                .or_default()
                .conflicts
                .push(range);
        }
        // The metering journal owns a single row per request. Preserve each
        // source's independent pricing veto even if a valid copy is read last.
        for event in events.iter().filter(|event| !event.usage_complete) {
            let at = event.timestamp.timestamp_millis();
            days.entry(at.div_euclid(DAY_MS))
                .or_default()
                .unpriced
                .push((at, event_key(event)?));
        }
        for replay in claims.replays {
            days.entry(replay.0.div_euclid(DAY_MS))
                .or_default()
                .replays
                .push(replay);
        }
        for claim in claims.records {
            days.entry(claim.proof.at.div_euclid(DAY_MS))
                .or_default()
                .claims
                .push(claim);
        }
        if let Some(pending) = days.get_mut(&OPEN_DAY) {
            // Open turns are collected from a map, not in log order.
            pending.activity.sort_unstable();
            pending.open_activity = claims.open_activity;
            pending.open_activity.sort_unstable();
            pending.links.sort_unstable();
        }
        let (fingerprint, file_proof) = match source {
            Ok((fp, proof)) => (Ok((fp.size, fp.modified_nanos)), proof),
            Err(old) => (Err(old), None),
        };
        let receipt = Checkpoint {
            schema_version: LOG_CACHE_SCHEMA_VERSION,
            identity_hash: self.stamp.clone(),
            blocks_version: BLOCK_VERSION,
            complete: evidence.complete,
            unattributed_until_ms: claims.unattributed.map(|(_, end)| end),
            file_proof,
            pending: days.contains_key(&OPEN_DAY),
            settled: false,
        };
        let blocks = days
            .iter()
            .map(|(&day, block)| Ok((day, (block.earliest(), serde_json::to_string(block)?))))
            .collect::<Result<_, serde_json::Error>>()?;
        let scope = (self.identity, self.stamp.as_str());
        let receipt_json = serde_json::to_string(&receipt)?;
        self.storage.codex_refresh(|db| {
            Storage::publish_rollout(
                db,
                scope,
                path,
                fingerprint,
                &receipt_json,
                blocks,
                Day::protected_changed,
            )?;
            if let Some(size) = packed_size.filter(|_| !claims.corrections.is_empty()) {
                upgrade::reconcile(db, scope, path, size, &days, events, &claims.corrections)?;
            }
            Ok(())
        })?;
        self.evidence.complete &= receipt.covers(self.historical_before);
        Ok(())
    }

    fn ingest(&mut self, path: &Path, archived: bool) -> Result<bool, LogCacheError> {
        let Ok(file) = File::open(path) else {
            return Ok(false);
        };
        let Some(revision) = Revision::read(&file) else {
            return Ok(false);
        };
        let fp = revision.metadata;
        // Do not persist platform file IDs. A missing proof never matches,
        // even if a legacy receipt has the same size, mtime and owner.
        let proof = revision
            .stamp
            .as_ref()
            .map(|stamp| crate::hashing::sha256_hex(stamp));
        if let Some(hit) = self
            .storage
            .load_log_events(PROVIDER, path, fp.size, fp.modified_nanos)?
            .and_then(|json| serde_json::from_str::<Checkpoint>(&json).ok())
            .filter(|hit| {
                hit.schema_version == LOG_CACHE_SCHEMA_VERSION
                    && hit.identity_hash == self.stamp
                    && (hit.blocks_version == BLOCK_VERSION
                        || (hit.blocks_version == 10 && hit.complete && !hit.pending))
                    && (archived || hit.unattributed_until_ms.is_none())
                    && proof.is_some()
                    && hit.file_proof == proof
                    && !hit.settled
            })
        {
            if !revision.current(&file, path) {
                return Ok(false);
            }
            self.evidence.complete &= hit.covers(self.historical_before);
            return Ok(true);
        }
        let packed = path.extension().is_some_and(|ext| ext == "zst");
        let content = if packed {
            compressed_rollout::read(&file, fp)
        } else {
            read_guarded_log(&file, fp)
        };
        let Some(content) = content else {
            return Ok(false);
        };
        let packed_size = packed.then_some(content.len() as u64);
        let (events, mut evidence, mut claims) = parse_rollout_with_proof(&content, self.expected);
        drop(content);
        if !revision.current(&file, path) {
            return Ok(false);
        }
        if proof.is_none() {
            // Preserve readable usage on filesystems without change identity,
            // but do not attest to silence, completion or a future cache hit.
            evidence.complete = false;
            evidence.links.clear();
            claims = Claims::default();
            evidence.conflicts.clear();
        }
        let keyed = events.iter().all(|event| event.source_id.is_some());
        evidence.complete &= keyed;
        if !archived || !keyed {
            claims.unattributed = None;
        }
        if let Some(span) = claims.unattributed {
            evidence.conflicts.push(span);
        }
        // A crash may leave journaled facts without a checkpoint, never the
        // reverse. Retrying uses the same durable keys and original log times.
        self.storage
            .record_usage_events(PROVIDER, self.identity, 1, &events, event_key)?;
        self.publish(
            path,
            Ok((fp, proof)),
            evidence,
            claims,
            &events,
            packed_size,
        )?;
        Ok(revision.current(&file, path))
    }

    fn recover(
        &mut self,
        paths: &[(PathBuf, bool)],
        discovered: bool,
    ) -> Result<(), LogCacheError> {
        let current = paths.iter().map(|(path, _)| path.as_path()).collect();
        let (legacy_owner, rows) =
            self.storage
                .guarded_log_recovery(PROVIDER, self.identity, PROVIDER, &current)?;
        let mut migrated = Vec::new();
        for (path, json) in rows {
            if let Ok(mut saved) = serde_json::from_str::<Checkpoint>(&json) {
                if saved.identity_hash == self.stamp {
                    let supported = saved.schema_version == LOG_CACHE_SCHEMA_VERSION
                        && (1..=BLOCK_VERSION).contains(&saved.blocks_version);
                    if !supported || !discovered || !matches!(path.try_exists(), Ok(false)) {
                        self.evidence.complete = false;
                        continue;
                    }
                    if !saved.settled || saved.pending {
                        // Atomically retire any open block (including v1, which
                        // had no pending flag). Never upgrade the old parser's
                        // completeness, ownership or closed historical evidence.
                        saved.settled = true;
                        saved.pending = false;
                        saved.file_proof = None;
                        self.storage.detach_rollout(
                            (self.identity, &self.stamp),
                            &path,
                            &json,
                            &serde_json::to_string(&saved)?,
                            OPEN_DAY,
                        )?;
                        self.lost_rollout = true;
                    }
                }
                continue;
            }
            if let Ok(old) = serde_json::from_str::<UnsplitCheckpoint>(&json) {
                if old.schema_version == LOG_CACHE_SCHEMA_VERSION && old.identity_hash == self.stamp
                {
                    self.evidence.complete &= matches!(path.try_exists(), Ok(false));
                    // Pre-index v12 digests have no timestamps. Keep the original
                    // points, but never attest to a partial digest comparison.
                    self.publish(
                        &path,
                        Err(&json),
                        Evidence {
                            points: old.points,
                            activity: old.activity,
                            ..Evidence::default()
                        },
                        Claims::default(),
                        &[],
                        None,
                    )?;
                }
                continue;
            }
            if !legacy_owner {
                self.evidence.complete = false;
                continue;
            }
            let Ok(old) = serde_json::from_str::<Legacy>(&json) else {
                self.evidence.complete = false;
                continue;
            };
            if old.identity_hash.is_some()
                || !(OLDEST_RECOVERABLE_LOG_SCHEMA..LOG_CACHE_SCHEMA_VERSION)
                    .contains(&old.schema_version)
            {
                self.evidence.complete = false;
                continue;
            }
            if !matches!(path.try_exists(), Ok(false)) {
                self.evidence.complete = false;
                continue;
            }
            self.storage
                .record_usage_events(PROVIDER, self.identity, 1, &old.events, event_key)?;
            migrated.push((path, json));
        }
        self.storage
            .prune_recovered_log_events(PROVIDER, &migrated)?;
        Ok(())
    }
}

type ReplayResult = (Vec<TokenEvent>, Evidence, Option<DateTime<Utc>>);

pub(super) fn scan(
    storage: &Storage,
    homes: &[PathBuf],
    account_identity: Option<&str>,
    expected_account_id: Option<&str>,
    replay_from: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<ReplayResult, LogCacheError> {
    let (paths, discovered) = discover_rollouts(homes);
    let identity = account_identity.unwrap_or_default();
    let expected = expected_account_id
        .map(str::trim)
        .filter(|id| !id.is_empty() && !identity.is_empty());
    // Neither the rolling replay nor any possible current weekly window
    // (including the pre-guard) may overlap an unowned archive.
    let week_start = now.timestamp_millis() - WEEK_MINUTES * 60_000;
    let historical_before = replay_from
        .map_or(week_start, |cut| cut.timestamp_millis().min(week_start))
        .saturating_sub(GUARD_MS);
    let mut scan = Scan {
        lost_rollout: false,
        storage,
        identity,
        expected,
        historical_before,
        stamp: usage_event_key(&(identity, expected))?,
        evidence: Evidence {
            complete: discovered && expected.is_some(),
            ..Evidence::default()
        },
    };
    scan.recover(&paths, discovered)?;
    for (path, archived) in &paths {
        if scan.ingest(path, *archived)? {
            crate::logging::local_usage_file_recovered(PROVIDER, path);
        } else {
            scan.evidence.complete = false;
            crate::logging::local_usage_file_failed(PROVIDER, path);
        }
    }
    // Reconcile the archived prefix once under the current ownership rules.
    let review_key = usage_event_key(&(BLOCK_VERSION, &scan.stamp))?;
    let prior = storage.rollout_review(identity, &review_key)?;
    if !scan.evidence.complete && prior.is_some() {
        // A gap can hide a revision. The first clean pass after it must
        // re-establish agreement, even if the weekly cut has since advanced.
        storage.set_rollout_review(identity, &review_key, None)?;
    }
    // With no proof for the prefix, establish agreement once from the full
    // journal. Unknown attribution is not a reason to reread years of logs.
    // A loss must reach the observation store even if another source would
    // otherwise invalidate the suffix and trigger a second native scan.
    let requested = replay_from.filter(|cut| {
        // A recent unproved write can age out before the next poll. Do not
        // strand it behind a moving replay cut with its old review verdict.
        let since = cut.timestamp_millis().saturating_sub(GUARD_MS);
        !scan.lost_rollout
            && (!scan.evidence.complete || prior.is_some_and(|verified| verified >= since))
    });
    let (mut events, actual): (Vec<TokenEvent>, _) = storage.codex_replay(identity, requested)?;
    let since = actual.map_or(i64::MIN, |t| t.timestamp_millis().saturating_sub(GUARD_MS));
    let stale_before = now.timestamp_millis().saturating_sub(STALE_OPEN_MS);
    if actual.is_some() {
        events.retain(|event| event.timestamp.timestamp_millis() >= since);
        scan.evidence.complete &= prior.is_some_and(|verified| verified >= since);
    }
    let mut legacy = HashMap::new();
    let mut claims = HashMap::new();
    let mut unpriced = HashSet::new();
    let mut replays = HashMap::<String, i64>::new();
    storage.read_rollout_days(&scan.stamp, since.div_euclid(DAY_MS), |block: Day| {
        scan.evidence
            .points
            .extend(block.points.into_iter().filter(|p| p.at_ms >= since));
        scan.evidence
            .activity
            .extend(block.activity.into_iter().filter(|&(_, end)| end >= since));
        for (start, last) in block.open_activity {
            if start < stale_before && last >= stale_before {
                scan.evidence.active_open.insert(start);
            }
        }
        scan.evidence
            .links
            .extend(block.links.into_iter().filter(|(_, end, _)| *end >= since));
        scan.evidence
            .conflicts
            .extend(block.conflicts.into_iter().filter(|&(_, end)| end >= since));
        unpriced.extend(
            block
                .unpriced
                .into_iter()
                .filter_map(|(at, key)| (at >= since).then_some(key)),
        );
        replays.extend(
            block
                .replays
                .into_iter()
                .filter_map(|(at, key)| (at >= since).then_some((key, at))),
        );
        for claim in block.claims.into_iter().filter(|c| c.proof.at >= since) {
            use std::collections::hash_map::Entry;
            match claims.entry(claim.key) {
                Entry::Vacant(slot) => {
                    slot.insert(claim.proof);
                }
                Entry::Occupied(mut slot) => {
                    slot.get_mut()
                        .merge(claim.proof, &mut scan.evidence.conflicts);
                }
            }
        }
        legacy.extend(
            block
                .facts
                .into_iter()
                .filter_map(|(at, digest)| (at >= since).then_some((digest, at))),
        );
    })?;
    // Do not erase the durable ledger: only exclude a proven redundant
    // historical row with this exact key and time. An active claim wins.
    if !replays.is_empty() {
        events.retain(|event| {
            event.source_id.as_ref().is_none_or(|key| {
                claims.contains_key(key)
                    || replays.get(key).copied() != Some(event.timestamp.timestamp_millis())
            })
        });
    }
    // Unknown live sources already failed the scan. A durable keyed fact
    // with no proof is never a match: veto its actual time even after it
    // ages out of the window in which it might be an in-flight write.
    let mut verified = i64::MAX;
    for event in &mut events {
        let at = event.timestamp.timestamp_millis();
        if let Some(claim) = event.source_id.as_ref().and_then(|key| claims.remove(key)) {
            let digest = usage_event_key(event)?;
            if claim.digest != digest {
                scan.evidence.conflicts.push(claim.span());
                if claim.at != at {
                    scan.evidence.conflicts.push((at, at));
                }
            }
            legacy.remove(&claim.digest);
            legacy.remove(&digest);
            // A malformed fallback is only a subtotal. A matching, complete
            // copy can prove the display count, never restore pricing.
            if !event.usage_complete
                && event.total_is_fallback
                && claim.at == at
                && !claim.ambiguous_total
            {
                if let Some(total) = claim.complete_total {
                    event.total = total;
                }
            }
        } else if (legacy.is_empty() || legacy.remove(&usage_event_key(event)?).is_none())
            && scan.evidence.complete
        {
            if event.source_id.is_none() || at <= 0 || at >= stale_before {
                verified = verified.min(at);
            }
            scan.evidence.conflicts.push((at, at));
        }
        if !unpriced.is_empty()
            && match event.source_id.as_ref() {
                Some(id) => unpriced.contains(id),
                None => unpriced.contains(&event_key(event)?),
            }
        {
            event.usage_complete = false;
            event.cache_usage = None;
        }
        scan.evidence.activity.push((at, at));
    }
    let evidence = &mut scan.evidence;
    for proof in claims.into_values() {
        verified = verified.min(proof.at);
        evidence.conflicts.push(proof.span());
    }
    for at in legacy.into_values() {
        verified = verified.min(at);
        evidence.conflicts.push((at, at));
    }
    evidence.conflicts.sort_unstable();
    // Keep real endpoints separate: an invalid future interval must not
    // absorb an otherwise valid disagreement and prevent its persistence.
    evidence.conflicts.dedup();
    if evidence.complete {
        evidence.complete = verified == i64::MAX;
        if prior != Some(verified) {
            storage.set_rollout_review(identity, &review_key, Some(verified))?;
        }
    }
    evidence.complete &= !scan.lost_rollout;
    evidence.activity.sort_unstable();
    // Two open calls can start at the same instant. Preserve multiplicity
    // even if one lacks credentials; no single completion can certify both.
    evidence.activity.dedup_by(|a, b| a == b && a.1 != i64::MAX);
    evidence.links.sort_unstable();
    evidence.points.sort_unstable_by(|a, b| {
        (a.at_ms, a.reset_ms)
            .cmp(&(b.at_ms, b.reset_ms))
            .then_with(|| a.percent.total_cmp(&b.percent))
    });
    evidence.points.dedup();
    Ok((events, scan.evidence, actual))
}

#[cfg(test)]
#[path = "rollout_evidence_tests.rs"]
mod tests;
