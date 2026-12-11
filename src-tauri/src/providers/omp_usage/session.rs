use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::pricing::RequestSpeed;

mod speed;
use speed::{historical_codex_speed, resolve_speed, RecordedCost, SpeedEvidence};

#[cfg(test)]
mod regression;

use super::super::log_usage::parse_log_timestamp;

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
    /// Replay requires proof from the raw journal: legacy `speed: null` can hide a tier conflict.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cost_recovery_allowed: bool,
    /// Original independent orchestration buckets; input/output/cache_read above already include them.
    #[serde(default)]
    pub(super) orchestration: Option<OrchestrationUsage>,
}

impl SessionUsageEvent {
    pub(super) fn is_astra_63_side_request(&self) -> bool {
        self.model == "gpt-6.3-astra"
            && self.entry_kind.as_deref() == Some("model_usage")
            && matches!(self.purpose.as_deref(), Some("recap" | "title-fork"))
    }

    pub(super) fn has_complete_usage(&self) -> bool {
        !self.incomplete_cache_write
            && self.orchestration.as_ref().is_none_or(|usage| usage.valid)
            && checked_bucket_total(self.token_buckets()) == Some(self.total)
    }

    fn token_buckets(&self) -> [u64; 4] {
        [self.input, self.output, self.cache_read, self.cache_write]
    }

    pub(super) fn recover_retained_speed(&mut self) {
        if self.speed.is_some()
            || !self.cost_recovery_allowed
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

/// Select the whole authoritative fact, never splice one copy's cost into another's tokens.
/// Original requests outrank legacy facts, which in turn outrank proven inherited copies.
/// Equal-provenance copies cannot replace retained facts from another session; rereading the
/// same source still applies parser corrections, including explicitly unknown tiers.
pub(super) fn merge_session_event(
    existing: &SessionUsageEvent,
    incoming: &SessionUsageEvent,
) -> SessionUsageEvent {
    let authority = |event: &SessionUsageEvent| match event.inherited_from_fork {
        Some(false) => 2,
        None => 1,
        Some(true) => 0,
    };
    if authority(existing) > authority(incoming)
        || (authority(existing) == authority(incoming)
            && existing.session_id != incoming.session_id)
    {
        existing.clone()
    } else {
        incoming.clone()
    }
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
    parse_session_usage(content, false)
}

pub(super) fn parse_session_usage(
    content: &str,
    exclude_image_usage: bool,
) -> Vec<SessionUsageEvent> {
    let mut events = Vec::new();
    let mut has_header = false;
    let mut session_id = None;
    let mut parent_session = false;
    let mut session_started_at = None;
    // Absent branch evidence permits inference; a present but invalid setting does not.
    let mut branch_tiers = HashMap::<String, Option<Option<RequestSpeed>>>::new();

    for line in content.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            // A damaged entry or an in-progress append must not hide later complete entries.
            continue;
        };
        let entry_type = entry.get("type").and_then(Value::as_str);
        if entry_type == Some("session") {
            has_header = true;
            session_id = entry.get("id").and_then(Value::as_str).map(str::to_owned);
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
        if exclude_image_usage && is_image_usage(entry_type, purpose, model) {
            continue;
        }
        let Some(usage) = message.get("usage").and_then(Value::as_object) else {
            continue;
        };
        let Some(timestamp) = entry
            .get("timestamp")
            .and_then(parse_timestamp)
            .or_else(|| message.get("timestamp").and_then(parse_timestamp))
        else {
            continue;
        };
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
            model: model.to_owned(),
            input,
            output,
            cache_read,
            cache_write,
            cache_write_1h,
            cache_write_12h,
            incomplete_cache_write,
            total,
            speed: None,
            entry_kind: entry_type.map(str::to_owned),
            purpose: purpose.map(str::to_owned),
            recorded_cost: usage.get("cost").and_then(RecordedCost::from_value),
            speed_evidence: None,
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
        event.cost_recovery_allowed = !tier_blocks_recovery
            && ["input", "output", "cacheRead", "cacheWrite"]
                .into_iter()
                .all(|key| usage.get(key).and_then(Value::as_u64).is_some());
        if event.speed.is_none()
            && event.cost_recovery_allowed
            && matches!(branch_tier, None | Some(Some(RequestSpeed::Standard)))
            && speed::standard_astra_side_request(&event, &entry, usage)
        {
            event.speed = Some(RequestSpeed::Standard);
            event.speed_evidence = Some(SpeedEvidence::Codex63PremiumRequests);
        }
        events.push(event);
    }
    events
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

fn parse_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(raw) = value.as_str() {
        parse_log_timestamp(raw)
    } else {
        DateTime::from_timestamp_millis(value.as_i64()?)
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
