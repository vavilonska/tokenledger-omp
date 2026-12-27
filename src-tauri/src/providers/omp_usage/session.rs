use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pricing::RequestSpeed;

mod speed;
use speed::{historical_codex_speed, resolve_speed, RecordedCost, SpeedEvidence};

#[cfg(test)]
mod regression;

use super::activity::{timestamp as parse_timestamp, JournalActivity};

use crate::providers::log_usage::JournalSummary;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SessionUsageEvent {
    pub(super) id: Option<String>,
    pub(super) response_id: Option<String>,
    #[serde(default)]
    pub(super) session_id: Option<String>,
    /// Some(true) proves this request predates a fork's creation. None is legacy/unproven,
    /// not an original: old journals may already contain the cost-reset fork copy.
    #[serde(default)]
    pub(super) inherited_from_fork: Option<bool>,
    /// One-based occurrence within this session's anonymous calls at the same time/model.
    /// Zero denotes a legacy cache; normalization restores the ordinal before journaling.
    #[serde(default)]
    pub(super) anonymous_occurrence: u64,
    pub(super) timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) started_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) request_link: Option<String>,
    /// Prompt write time when it differs from the metered start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) request_started_ms: Option<i64>,
    /// Other explicitly linked prompts answered by this same metered call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) queued_links: Vec<(i64, String)>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) dedup_conflict: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) pricing_conflict: bool,
    // Unlike metering and identity conflicts, a disagreement on inferred
    // speed only vetoes pricing while that level of proof is authoritative.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    speed_dispute: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) time_unverified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conflict_end_ms: Option<i64>,
    // Provenance is not part of the durable event key. Only a single
    // identified source may revise the billing evidence for its own row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<[u64; 2]>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) multiple_sources: bool,
    pub(super) model: String,
    pub(super) input: u64,
    pub(super) output: u64,
    pub(super) cache_read: u64,
    /// Includes both explicitly identified long cache-write buckets.
    pub(super) cache_write: u64,
    pub(super) cache_write_1h: u64,
    #[serde(default)]
    pub(super) cache_write_12h: u64,
    #[serde(default)]
    pub(super) incomplete_cache_write: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    invalid_token_field: bool,
    pub(super) total: u64,
    #[serde(default)]
    pub(super) cache_usage: Option<(u64, u64)>,
    // Legacy is_fast was inferred from the branch, including auxiliary calls. Ignore it.
    #[serde(default)]
    pub(super) speed: Option<RequestSpeed>,
    #[serde(default)]
    pub(super) entry_kind: Option<String>,
    #[serde(default)]
    pub(super) purpose: Option<String>,
    #[serde(default)]
    pub(super) recorded_cost: Option<RecordedCost>,
    #[serde(default)]
    pub(super) speed_evidence: Option<SpeedEvidence>,
    // Invalid or mutually exclusive tier metadata is positive evidence
    // against a price. A missing tier, in contrast, can be supplemented.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    tier_blocked: bool,
    // A producer's rejected speed proof (including premiumRequests) is
    // not the same as an absent hint when two originals are reconciled.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    inference_blocked: bool,
    /// Replay requires positive permission from the raw journal. Neither an absent
    /// `cost_recovery_blocked` nor a legacy `speed: null` rules out a tier conflict.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cost_recovery_allowed: bool,
    /// Original independent orchestration buckets; input/output/cache_read above already include them.
    #[serde(default)]
    pub(super) orchestration: Option<OrchestrationUsage>,
}

impl SessionUsageEvent {
    pub(super) fn is_memory(&self) -> bool {
        self.entry_kind.as_deref() == Some("model_usage")
            && self.purpose.as_deref() == Some("memory")
    }

    pub(super) fn interval(&self) -> (i64, i64) {
        let at = self.timestamp.timestamp_millis();
        (
            self.started_ms.unwrap_or(at),
            self.conflict_end_ms.unwrap_or(at),
        )
    }

    fn speed_priority(&self) -> u8 {
        match self.speed_evidence {
            Some(SpeedEvidence::ExplicitTier) => 2,
            Some(SpeedEvidence::AssistantBranch) => 1,
            _ => 0,
        }
    }

    pub(super) fn has_pricing_conflict(&self) -> bool {
        self.pricing_conflict || self.speed_dispute
    }

    pub(super) fn has_dedup_conflict(&self) -> bool {
        // Only permanent contradictions belong in quota_vetoes. An unpriced
        // request already blocks extrapolation and counts as real activity.
        // A later tier can settle inference; an original can supersede forks.
        self.dedup_conflict
            || (self.inherited_from_fork == Some(false)
                && (self.pricing_conflict
                    || (self.speed_dispute
                        && self.speed_evidence == Some(SpeedEvidence::ExplicitTier))))
    }

    fn merged_speed_dispute(&self, other: &Self) -> bool {
        use std::cmp::Ordering;
        if self.is_memory() && other.is_memory() {
            return false;
        }
        // Reduce only peers at the strongest observed level. In particular,
        // resolving a counter disagreement must not erase an explicit split.
        match self.speed_priority().cmp(&other.speed_priority()) {
            Ordering::Greater => self.speed_dispute,
            Ordering::Less => other.speed_dispute,
            Ordering::Equal => {
                self.speed_dispute
                    || other.speed_dispute
                    || match (self.speed, other.speed) {
                        (Some(a), Some(b)) => a != b,
                        (Some(_), None) => other.inference_blocked,
                        (None, Some(_)) => self.inference_blocked,
                        (None, None) => false,
                    }
            }
        }
    }

    fn disagrees_on_price(&self, other: &Self) -> bool {
        self.model != other.model
            || self.timestamp != other.timestamp
            || self.total != other.total
            || self.token_buckets() != other.token_buckets()
            || self.cache_write_1h != other.cache_write_1h
            || self.cache_write_12h != other.cache_write_12h
            || self.has_complete_usage() != other.has_complete_usage()
            || ((self.tier_blocked || other.tier_blocked)
                && !(self.is_memory() && other.is_memory()))
            || (self.entry_kind.is_some()
                && other.entry_kind.is_some()
                && self.is_memory() != other.is_memory())
    }

    // Equal-authority copies choose a whole observation, independently of
    // traversal order. A contradictory amount is never priced from this choice.
    fn display_rank(&self) -> impl Ord + '_ {
        (
            self.total,
            self.token_buckets(),
            self.cache_write_1h,
            self.cache_write_12h,
            self.has_complete_usage(),
            self.speed_priority(),
            self.speed.map(|speed| speed as u8),
            self.inference_blocked,
            self.timestamp,
            &self.model,
        )
    }

    pub(super) fn has_tokens(&self) -> bool {
        self.total != 0
            || self.token_buckets() != [0; 4]
            || self.cache_write_1h != 0
            || self.cache_write_12h != 0
    }

    pub(super) fn is_astra_63_side_request(&self) -> bool {
        self.model == "gpt-6.3-astra" && self.entry_kind.as_deref() == Some("model_usage")
    }

    pub(super) fn needs_astra_source(&self) -> bool {
        self.is_astra_63_side_request()
            && match (self.speed, self.speed_evidence) {
                (Some(_), Some(SpeedEvidence::ExplicitTier)) => false,
                (Some(RequestSpeed::Standard), Some(SpeedEvidence::Codex63PremiumRequests))
                | (
                    Some(RequestSpeed::Standard | RequestSpeed::Fast),
                    Some(SpeedEvidence::Omp198Codex63Cost),
                ) => self.inherited_from_fork != Some(false),
                _ => true,
            }
    }

    pub(super) fn has_complete_usage(&self) -> bool {
        !self.incomplete_cache_write
            && !self.invalid_token_field
            && self.orchestration.as_ref().is_none_or(|usage| usage.valid)
            && checked_bucket_total(self.token_buckets()) == Some(self.total)
    }

    fn token_buckets(&self) -> [u64; 4] {
        [self.input, self.output, self.cache_read, self.cache_write]
    }

    pub(super) fn recover_retained_speed(&mut self) {
        if self.speed.is_some()
            || !self.cost_recovery_allowed
            || self.inference_blocked
            || self.inherited_from_fork != Some(false)
            || self.cache_usage.is_none()
            || !self.has_complete_usage()
        {
            return;
        }
        if let Some(speed) = self
            .recorded_cost
            .as_ref()
            .and_then(|cost| historical_codex_speed(&self.model, self.token_buckets(), cost))
        {
            self.speed = Some(speed);
            self.speed_evidence = Some(SpeedEvidence::HistoricalCodexCost);
        }
    }

    pub(super) fn is_image_usage(&self) -> bool {
        is_image_usage(
            self.entry_kind.as_deref(),
            self.purpose.as_deref(),
            &self.model,
        )
    }
}

fn checked_bucket_total(buckets: [u64; 4]) -> Option<u64> {
    buckets.into_iter().try_fold(0_u64, u64::checked_add)
}

fn is_image_usage(entry_kind: Option<&str>, purpose: Option<&str>, model: &str) -> bool {
    (entry_kind == Some("model_usage") && purpose == Some("image-gen"))
        || model == super::OMP_CODEX_IMAGE_MODEL
}

pub(super) fn stamp_sources(path: &std::path::Path, events: &mut [SessionUsageEvent]) {
    use sha2::{Digest, Sha256};
    if events.is_empty() {
        return;
    }
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    let source = [
        u64::from_le_bytes(digest[..8].try_into().unwrap()),
        u64::from_le_bytes(digest[8..16].try_into().unwrap()),
    ];
    // Two rows with the same durable identity are not a single-file revision.
    let mut seen = std::collections::HashSet::new();
    for event in events {
        event.source = Some(source);
        if let Some(key) = super::request_key(
            event.response_id.as_deref(),
            event.id.as_deref(),
            event.timestamp,
            &event.model,
        ) {
            event.multiple_sources |= !seen.insert(key);
        }
    }
}

/// Select the whole authoritative fact, never splice one copy's cost into another's tokens.
/// Original requests outrank legacy facts, which in turn outrank proven inherited copies.
/// A matching session is not proof that two copies came from one file.
pub(super) fn merge_session_event(
    existing: &SessionUsageEvent,
    incoming: &SessionUsageEvent,
) -> SessionUsageEvent {
    let authority = |event: &SessionUsageEvent| match event.inherited_from_fork {
        Some(false) => 2,
        None => 1,
        Some(true) => 0,
    };
    let equal_authority = authority(existing) == authority(incoming);
    let distinct = existing.multiple_sources
        || incoming.multiple_sources
        || existing.session_id != incoming.session_id
        || existing
            .source
            .zip(incoming.source)
            .is_some_and(|(a, b)| a != b);
    // An unstamped legacy copy cannot prove a same-file correction.
    let independent = distinct
        || ((existing.response_id.is_some() || existing.id.is_some())
            && (existing.source.is_none() || incoming.source.is_none()));
    // Billing disputes are local to one provenance level. Keep the winning
    // level's dispute on promotion, never the superseded copies' dispute.
    let peer_conflict = equal_authority
        && (existing.pricing_conflict
            || incoming.pricing_conflict
            || (independent && existing.disagrees_on_price(incoming)));
    let mut selected = if authority(existing) > authority(incoming)
        || (equal_authority
            && (independent || peer_conflict)
            && existing.display_rank() > incoming.display_rank())
    {
        existing.clone()
    } else {
        incoming.clone()
    };
    // An inherited row carries a different session namespace; it cannot
    // authenticate a completion for the parent or contradict its digest.
    let links_disagree = existing.inherited_from_fork != Some(true)
        && incoming.inherited_from_fork != Some(true)
        && existing
            .request_link
            .as_deref()
            .zip(incoming.request_link.as_deref())
            .is_some_and(|(a, b)| {
                a != b
                    || existing.request_started_ms != incoming.request_started_ms
                    || existing.queued_links != incoming.queued_links
            });
    // A pre-tree scan may have recorded only the assistant's inner clock.
    // Widening that unlinked span from the very same source is new evidence,
    // not a contradictory copy. Never retract an earlier witnessed start.
    let starts_disagree = existing
        .started_ms
        .zip(incoming.started_ms)
        .is_some_and(|(a, b)| {
            a != b
                && !(b < a
                    && !independent
                    && existing.source.is_some()
                    && existing.id == incoming.id
                    && existing.response_id == incoming.response_id
                    && existing.request_link.is_none()
                    && !incoming.time_unverified)
        });
    let (a, b) = existing.interval();
    let (c, d) = incoming.interval();
    let at = selected.timestamp.timestamp_millis();
    selected.started_ms = (a.min(c) < at).then_some(a.min(c));
    selected.conflict_end_ms = (b.max(d) > at).then_some(b.max(d));
    selected.multiple_sources |= equal_authority && distinct;
    if equal_authority && independent {
        selected.speed_dispute = existing.merged_speed_dispute(incoming);
        selected.multiple_sources |= selected.speed_dispute;
    }
    selected.pricing_conflict |= peer_conflict;
    selected.dedup_conflict = existing.dedup_conflict
        || incoming.dedup_conflict
        || existing.timestamp != incoming.timestamp
        || existing.model != incoming.model
        || starts_disagree
        || links_disagree;
    if selected.dedup_conflict || (equal_authority && independent) {
        selected.time_unverified |= existing.time_unverified || incoming.time_unverified;
    }
    if selected.has_dedup_conflict() || selected.inherited_from_fork != Some(false) {
        selected.request_link = None;
        selected.request_started_ms = None;
        selected.queued_links.clear();
    } else if selected.request_link.is_none() {
        if let Some(proven) = [existing, incoming].into_iter().find(|event| {
            event.request_link.is_some()
                && event.session_id == selected.session_id
                && event.inherited_from_fork == Some(false)
                && event.started_ms == selected.started_ms
        }) {
            selected.request_link.clone_from(&proven.request_link);
            selected.request_started_ms = proven.request_started_ms;
            selected.queued_links.clone_from(&proven.queued_links);
        }
    }
    selected
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct OrchestrationUsage {
    input: u64,
    output: u64,
    cache_read: u64,
    valid: bool,
}

impl OrchestrationUsage {
    fn from_value(value: &Value) -> Self {
        let mut usage = Self {
            input: 0,
            output: 0,
            cache_read: 0,
            valid: true,
        };
        let Some(object) = value.as_object() else {
            usage.valid = false;
            return usage;
        };
        for (key, value) in object {
            let bucket = match key.as_str() {
                "input" => &mut usage.input,
                "output" => &mut usage.output,
                "cacheRead" => &mut usage.cache_read,
                _ => {
                    usage.valid = false;
                    continue;
                }
            };
            if let Some(tokens) = value.as_u64() {
                *bucket = tokens;
            } else {
                usage.valid = false;
            }
        }
        usage
    }

    fn merge_into(&mut self, buckets: &mut [u64; 3]) {
        for (bucket, extra) in buckets
            .iter_mut()
            .zip([self.input, self.output, self.cache_read])
        {
            match bucket.checked_add(extra) {
                Some(total) => *bucket = total,
                None => {
                    *bucket = u64::MAX;
                    self.valid = false;
                }
            }
        }
    }
}

#[cfg(test)]
pub(super) fn parse_jsonl(content: &str) -> Vec<SessionUsageEvent> {
    parse_session_usage(content, None, None).unwrap().0
}

pub(super) fn parse_session_usage(
    content: &str,
    mut images: Option<&mut Vec<(String, i64, i64)>>,
    path: Option<&std::path::Path>,
) -> Result<(Vec<SessionUsageEvent>, JournalSummary), serde_json::Error> {
    let mut evidence = JournalSummary::default();
    let mut activity = JournalActivity::omp();
    let mut complete = true;
    let mut events = Vec::new();
    let mut has_header = false;
    let mut session_id = None;
    let mut nul_damage = false;
    let mut parent_session = false;
    let mut session_started_at = None;
    // Absent branch evidence permits inference; a present but invalid setting does not.
    let mut branch_tiers = HashMap::<String, Option<Option<RequestSpeed>>>::new();

    for line in content.lines() {
        let Ok(entry) = crate::providers::log_usage::parse_omp_json(line) else {
            // A damaged entry or an in-progress append must not hide later complete entries.
            if !line.trim().is_empty() {
                activity.invalid();
                nul_damage |= line.as_bytes().contains(&0);
            }
            continue;
        };
        // Legacy metering can fill in UTC, but not even a second valid
        // timestamp can establish the missing offset of a damaged record.
        let guessed = [entry.get("timestamp"), entry["message"].get("timestamp")]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|raw| !super::activity::explicit_timezone(raw));
        evidence.unverified_clock |= guessed;
        let entry_type = entry.get("type").and_then(Value::as_str);
        if entry_type == Some("session") {
            if has_header {
                evidence
                    .links
                    .extend(activity.pending_links(session_id.as_deref()));
                complete &= std::mem::replace(&mut activity, JournalActivity::omp())
                    .finish(&mut evidence.activity);
            }
            session_id = entry.get("id").and_then(Value::as_str).map(str::to_owned);
            // Bind the actual header to the receipt computed from this
            // guarded snapshot. Multiple sessions cannot prove one main.
            evidence.clock_matches = !has_header
                && path.is_some_and(|path| {
                    super::discovery::clock_matches_header(
                        path,
                        session_id.as_deref(),
                        entry.get("parentSession").and_then(Value::as_str),
                    )
                });
            has_header = true;
            parent_session = entry.get("parentSession").and_then(Value::as_str).is_some();
            session_started_at = entry.get("timestamp").and_then(parse_timestamp);
            branch_tiers.clear();
            continue;
        }
        if !has_header {
            // In particular, title slots may precede the header. Arbitrary artifact JSONL
            // without a session header is not a usage journal.
            continue;
        }

        let inherited_tier = entry
            .get("parentId")
            .and_then(Value::as_str)
            .and_then(|parent| branch_tiers.get(parent))
            .copied()
            .flatten();
        let branch_tier = if entry_type == Some("service_tier_change") {
            Some(match entry.get("serviceTier") {
                Some(Value::Null) => Some(RequestSpeed::Standard),
                Some(Value::Object(tiers)) if !tiers.contains_key("openai") => {
                    Some(RequestSpeed::Standard)
                }
                Some(value) => speed::explicit_tier(value),
                None => None,
            })
        } else {
            inherited_tier
        };
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            // Every tree entry carries inherited state, even non-usage messages. Id-less
            // metadata cannot move a branch or overwrite another branch's tier.
            branch_tiers.insert(id.to_owned(), branch_tier);
        }

        // Conflicting duplicate fields are non-string sentinels, including
        // on the envelope. A damaged envelope cannot establish silence.
        if (entry.get("type").is_some() && entry_type.is_none())
            || (entry_type == Some("message") && entry["message"]["role"].as_str().is_none())
        {
            activity.invalid();
            continue;
        }
        let span = activity.observe(&entry);
        // A recent entry or stream update keeps the entire file live, even
        // after restoration from a backup carrying an older filesystem time.
        if !guessed {
            if let Some(at) = span
                .map(|(at, _)| at)
                .or_else(|| entry.get("timestamp").and_then(parse_timestamp))
                .or_else(|| entry["message"].get("timestamp").and_then(parse_timestamp))
            {
                let end = at.timestamp_millis();
                let start = span.and_then(|(_, start)| start).unwrap_or(end);
                if start >= 1_000_000_000_000
                    && (evidence.earliest_ms == 0 || start < evidence.earliest_ms)
                {
                    evidence.earliest_ms = start;
                }
                evidence.latest_ms = evidence.latest_ms.max(end);
            }
        }
        let message = match entry_type {
            Some("message") => match entry.get("message") {
                Some(message)
                    if message.get("role").and_then(Value::as_str) == Some("assistant") =>
                {
                    message
                }
                _ => continue,
            },
            Some("model_usage") => &entry,
            _ => continue,
        };
        if message.get("provider").and_then(Value::as_str) != Some("openai-codex") {
            continue;
        }
        let model = message
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let purpose = entry.get("purpose").and_then(Value::as_str);
        if let Some(images) = images.as_deref_mut() {
            if is_image_usage(entry_type, purpose, model) {
                if let Some((timestamp, start)) = span {
                    let key = super::session_key(
                        message.get("responseId").and_then(Value::as_str),
                        entry.get("id").and_then(Value::as_str),
                        session_id.as_deref(),
                        timestamp,
                        model,
                        0,
                    )?;
                    let end = timestamp.timestamp_millis();
                    images.push((key, start.unwrap_or(end), end));
                }
                continue;
            }
        }
        let Some(usage) = message.get("usage").and_then(Value::as_object) else {
            continue;
        };
        let Some((timestamp, started_ms)) = span else {
            continue;
        };
        // Omitted legacy fields default to zero. A present, invalid bucket
        // must not certify itself via a total derived from that same fallback.
        let invalid_token_field = ["input", "output", "cacheRead", "totalTokens"]
            .iter()
            .any(|key| usage.get(*key).is_some_and(|v| v.as_u64().is_none()));
        let input = usage.get("input").and_then(Value::as_u64).unwrap_or(0);
        let output = usage.get("output").and_then(Value::as_u64).unwrap_or(0);
        let cache_read = usage.get("cacheRead").and_then(Value::as_u64).unwrap_or(0);
        // OMP's top-level buckets exclude orchestration; producer cost includes both.
        let mut orchestration = usage
            .get("orchestration")
            .map(OrchestrationUsage::from_value);
        let mut billable = [input, output, cache_read];
        if let Some(orchestration) = &mut orchestration {
            orchestration.merge_into(&mut billable);
        }
        let [input, output, cache_read] = billable;
        let orchestration_complete = orchestration.as_ref().is_none_or(|usage| usage.valid);
        let cache_write = usage.get("cacheWrite").and_then(Value::as_u64).unwrap_or(0);
        let cache_write_1h = usage
            .get("cacheWrite1h")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write_12h = usage
            .get("cacheWrite12h")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let incomplete_cache_write =
            ["cacheWrite", "cacheWrite1h", "cacheWrite12h"]
                .iter()
                .any(|key| {
                    usage
                        .get(*key)
                        .is_some_and(|value| value.as_u64().is_none())
                })
                || cache_write_1h
                    .checked_add(cache_write_12h)
                    .is_none_or(|long| long > cache_write);
        // A usable reported total stays authoritative for token display, not pricing.
        let total = usage
            .get("totalTokens")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| {
                checked_bucket_total([input, output, cache_read, cache_write]).unwrap_or(u64::MAX)
            });
        let cache_usage = (|| {
            usage.get("input")?.as_u64()?;
            usage.get("cacheRead")?.as_u64()?;
            usage.get("cacheWrite")?.as_u64()?;
            if !orchestration_complete || incomplete_cache_write {
                return None;
            }
            let prompt = input.checked_add(cache_read)?.checked_add(cache_write)?;
            Some((cache_read, prompt))
        })();
        let request_started_ms = activity.closed_start().filter(|&ms| Some(ms) != started_ms);
        let (request_link, queued_links) = activity.take_closed_links(session_id.as_deref());
        let mut event = SessionUsageEvent {
            cache_usage,
            session_id: session_id.clone(),
            inherited_from_fork: if parent_session {
                session_started_at.map(|started_at| timestamp < started_at)
            } else {
                Some(false)
            },
            anonymous_occurrence: 0,
            id: entry
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            response_id: message
                .get("responseId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            timestamp,
            started_ms,
            request_started_ms: request_started_ms.filter(|_| request_link.is_some()),
            request_link,
            queued_links,
            dedup_conflict: false,
            pricing_conflict: false,
            speed_dispute: false,
            time_unverified: !activity.time_verified(),
            conflict_end_ms: None,
            source: None,
            multiple_sources: false,
            model: model.to_owned(),
            input,
            output,
            cache_read,
            cache_write,
            cache_write_1h,
            cache_write_12h,
            incomplete_cache_write,
            invalid_token_field,
            total,
            speed: None,
            entry_kind: entry_type.map(str::to_owned),
            purpose: purpose.map(str::to_owned),
            recorded_cost: usage.get("cost").and_then(RecordedCost::from_value),
            speed_evidence: None,
            tier_blocked: false,
            inference_blocked: false,
            cost_recovery_allowed: false,
            orchestration,
        };
        let (speed, speed_evidence, tier_blocks_recovery) = resolve_speed(
            message,
            entry_type == Some("message"),
            branch_tier,
            model,
            event.token_buckets(),
            event
                .recorded_cost
                .as_ref()
                .filter(|_| event.has_complete_usage()),
            usage,
        );
        event.speed = speed;
        event.speed_evidence = speed_evidence;
        event.tier_blocked = tier_blocks_recovery;
        event.cost_recovery_allowed = !tier_blocks_recovery
            && ["input", "output", "cacheRead", "cacheWrite"]
                .into_iter()
                .all(|key| usage.get(key).and_then(Value::as_u64).is_some());
        if event.speed.is_none() && event.cost_recovery_allowed {
            if let Some((speed, proof)) =
                speed::astra_side_request_speed(&event, &entry, usage, branch_tier)
            {
                event.speed = Some(speed);
                event.speed_evidence = Some(proof);
            }
        }
        event.inference_blocked = event.speed.is_none()
            && !tier_blocks_recovery
            && (usage.contains_key("cost")
                && !event
                    .recorded_cost
                    .as_ref()
                    .is_some_and(RecordedCost::zeroed)
                || (matches!(model, "gpt-6.2-astra" | "gpt-6.2-sol")
                    || event.is_astra_63_side_request())
                    && usage.contains_key("premiumRequests"));
        events.push(event);
    }
    evidence
        .links
        .extend(activity.pending_links(session_id.as_deref()));
    complete &= activity.finish(&mut evidence.activity);
    evidence.incomplete = !complete;
    evidence.clock_matches |= !has_header && nul_damage;
    Ok((events, evidence))
}

pub(super) fn normalize_anonymous_occurrences(events: &mut [SessionUsageEvent]) {
    let mut occurrences = HashMap::new();
    for event in events {
        if event.id.is_some() || event.response_id.is_some() {
            continue;
        }
        let occurrence = occurrences
            .entry((&event.session_id, event.timestamp, &event.model))
            .or_insert(0_u64);
        *occurrence += 1;
        event.anonymous_occurrence = *occurrence;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::{parse_jsonl, RequestSpeed};

    fn call(id: &str, parent: Option<&str>) -> Value {
        json!({
            "type": "message", "id": id, "parentId": parent,
            "timestamp": "2026-09-08T01:02:03Z",
            "message": {
                "role": "assistant", "provider": "openai-codex", "model": "gpt-5",
                "responseId": format!("response-{id}"),
                "usage": {"input": 10, "output": 20, "cacheRead": 30, "cacheWrite": 40,
                    "cacheWrite1h": 15, "reasoningTokens": 8, "cost": {"total": 0}}
            }
        })
    }

    fn journal(entries: &[Value]) -> String {
        std::iter::once(json!({"type": "session", "id": "session"}))
            .chain(entries.iter().cloned())
            .map(|entry| entry.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn same_journal_can_widen_an_unlinked_assistant_clock_but_not_move_a_proven_start() {
        let mut reply = call("answer", Some("meta"));
        reply["message"]["timestamp"] = json!("2026-09-08T01:02:02Z");
        let mut inner = parse_jsonl(&journal(std::slice::from_ref(&reply))).remove(0);
        let prompt = json!({"type":"message","id":"ask","timestamp":"2026-09-08T01:02:00Z",
            "message":{"role":"user","provider":"openai-codex"}});
        let meta = json!({"type":"custom_message","id":"meta","parentId":"ask"});
        let mut full = parse_jsonl(&journal(&[prompt, meta, reply])).remove(0);
        inner.source = Some([1, 2]);
        full.source = inner.source;
        let merged = super::merge_session_event(&inner, &full);
        assert!(!merged.has_dedup_conflict());
        assert_eq!(merged.interval(), full.interval());
        assert!(merged.interval().0 < inner.interval().0);
        assert!(super::merge_session_event(&merged, &inner).has_dedup_conflict());
        inner.source = Some([3, 4]);
        assert!(super::merge_session_event(&inner, &full).has_dedup_conflict());
    }

    #[test]
    fn includes_auxiliary_calls_but_not_parent_task_summaries() {
        let assistant = call("assistant", None);
        let auxiliary = json!({
            "type": "model_usage", "id": "auxiliary", "parentId": "assistant",
            "timestamp": "2026-09-08 01:02:03.123456 UTC",
            "purpose": "title", "provider": "openai-codex", "model": "gpt-5-mini",
            "usage": {"input": 3, "output": 4, "totalTokens": 7}
        });
        let mut task_summary = call("summary", Some("assistant"));
        task_summary["message"]["role"] = json!("toolResult");
        task_summary["message"]["toolName"] = json!("task");
        let mut other_provider = call("other", None);
        other_provider["message"]["provider"] = json!("openai");
        let mut no_usage = call("no-usage", None);
        no_usage["message"].as_object_mut().unwrap().remove("usage");
        let events = parse_jsonl(&journal(&[
            assistant,
            auxiliary,
            task_summary,
            other_provider,
            no_usage,
        ]));
        assert_eq!(
            events.iter().map(|event| event.total).collect::<Vec<_>>(),
            [100, 7]
        );
        assert_eq!(events[0].response_id.as_deref(), Some("response-assistant"));
        assert_eq!(events[1].id.as_deref(), Some("auxiliary"));
        assert_eq!(events[1].timestamp.timestamp_subsec_millis(), 123);
    }

    #[test]
    fn counts_disjoint_buckets_without_readding_reasoning_or_one_hour_writes() {
        let first = call("first", None);
        let mut reported = call("reported", None);
        reported["message"]["usage"]["totalTokens"] = json!(123);
        let mut saturated = call("saturated", None);
        saturated["message"]["usage"]["input"] = json!(u64::MAX);
        let events = parse_jsonl(&journal(&[first, reported, saturated]));
        assert_eq!(events[0].total, 100);
        assert_eq!(
            (events[0].input, events[0].output, events[0].cache_read),
            (10, 20, 30)
        );
        assert_eq!((events[0].cache_write, events[0].cache_write_1h), (40, 15));
        assert_eq!(events[1].total, 123);
        assert_eq!(events[2].total, u64::MAX);
    }

    #[test]
    fn restores_branch_tiers_and_prefers_explicit_call_metadata() {
        let mut explicit = call("explicit", Some("fast"));
        explicit["message"]["service_tier"] = json!("default");
        let mut explicit_fast = call("explicit-fast", Some("standard"));
        explicit_fast["message"]["serviceTier"] = json!({"openai": "priority"});
        let events = parse_jsonl(&journal(&[
            call("root", None),
            json!({"type": "service_tier_change", "id": "fast", "parentId": "root",
                "serviceTier": {"openai": "priority", "anthropic": "default"}}),
            call("fast-call", Some("fast")),
            json!({"type": "service_tier_change", "id": "standard", "parentId": "fast",
                "serviceTier": null}),
            call("standard-call", Some("standard")),
            json!({"type": "title", "title": "Unrelated metadata"}),
            call("restored", Some("fast-call")),
            call("other-branch", Some("root")),
            explicit,
            call("after-explicit", Some("explicit")),
            explicit_fast,
            call("after-explicit-fast", Some("explicit-fast")),
            call("unknown-parent", Some("missing")),
        ]));
        assert_eq!(
            events.iter().map(|event| event.speed).collect::<Vec<_>>(),
            [
                None,
                Some(RequestSpeed::Fast),
                Some(RequestSpeed::Standard),
                Some(RequestSpeed::Fast),
                None,
                Some(RequestSpeed::Standard),
                Some(RequestSpeed::Fast),
                Some(RequestSpeed::Fast),
                Some(RequestSpeed::Standard),
                None,
            ]
        );
    }

    #[test]
    fn tolerates_partial_lines_and_requires_a_session_header() {
        let first = call("first", None);
        let second = call("second", None);
        let artifact = format!("{first}\n{second}");
        assert!(parse_jsonl(&artifact).is_empty());
        let content = format!(
            "{{\"type\":\"title\",\"title\":\"Slot\"}}\n{}\n{{bad json\n{second}\n{{\"type\":",
            journal(&[first])
        );
        assert_eq!(
            parse_jsonl(&content)
                .iter()
                .map(|event| event.id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }
}
