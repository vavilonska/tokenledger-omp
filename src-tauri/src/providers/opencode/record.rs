use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::pricing::{ModelPricing, TokenBreakdown};

pub(crate) const GO_PROVIDER_ID: &str = "opencode-go";
pub(super) const EPOCH_MILLISECONDS_THRESHOLD: i64 = 100_000_000_000;
const HOSTED_PROVIDER_IDS: [&str; 2] = [GO_PROVIDER_ID, "opencode"];
const MAX_TOKEN_VALUE: f64 = 1_000_000_000_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CostProvenance {
    Exact,
    Estimated,
}

#[derive(Debug, Clone)]
pub(crate) struct UsageRecord {
    pub(crate) timestamp: DateTime<Utc>,
    pub(crate) model: String,
    pub(crate) tokens: u64,
    pub(crate) cost: Option<f64>,
    pub(crate) cost_provenance: CostProvenance,
    pub(crate) incomplete_cost: bool,
    pub(crate) unknown_model: bool,
    pub(crate) cache_usage: Option<(u64, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ParsedMessage {
    pub(super) message_id: String,
    session_id: String,
    pub(super) timestamp: DateTime<Utc>,
    provider_id: String,
    model: String,
    tokens: Option<ParsedTokens>,
    cost: StoredCost,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retained_fee: Option<RecordedFee>,
}

impl ParsedMessage {
    fn usage_tokens(&self, parts: &[ParsedPart]) -> ParsedTokens {
        self.tokens
            .filter(|tokens| tokens.has_usage())
            .unwrap_or_else(|| {
                let part_tokens = parts
                    .iter()
                    .filter_map(|part| part.tokens)
                    .fold(ParsedTokens::default(), ParsedTokens::saturating_add);
                if part_tokens.has_usage() {
                    part_tokens
                } else {
                    self.tokens.unwrap_or(part_tokens)
                }
            })
    }

    fn pricing_details(
        &self,
        parts: &[ParsedPart],
        pricing: &ModelPricing,
    ) -> (ParsedTokens, Option<f64>, CostProvenance, bool) {
        let tokens = self.usage_tokens(parts);
        let (cost, provenance, incomplete) = match (self.cost, self.retained_fee) {
            (StoredCost::Exact(cost), _) | (_, Some(RecordedFee::Message(cost))) => {
                (Some(cost), CostProvenance::Exact, false)
            }
            (_, Some(RecordedFee::Steps { amount, complete })) => {
                (Some(amount), CostProvenance::Exact, !complete)
            }
            (StoredCost::Invalid | StoredCost::Missing, None) if !parts.is_empty() => {
                let totals_match = self.tokens.is_none_or(ParsedTokens::totals_match);
                let (cost, provenance, incomplete) = cost_from_parts(parts, |tokens| {
                    if totals_match {
                        estimate_cost(
                            pricing,
                            &self.provider_id,
                            &self.model,
                            tokens,
                            self.timestamp,
                        )
                    } else {
                        None
                    }
                });
                // A contradictory message cannot establish complete coverage by its steps.
                (cost, provenance, incomplete || !totals_match)
            }
            (StoredCost::Invalid, None) => (None, CostProvenance::Exact, false),
            (StoredCost::Missing, None) => (
                estimate_cost(
                    pricing,
                    &self.provider_id,
                    &self.model,
                    tokens,
                    self.timestamp,
                ),
                CostProvenance::Estimated,
                false,
            ),
        };
        (
            tokens,
            cost,
            provenance,
            incomplete || (cost.is_none() && tokens.has_usage()),
        )
    }

    pub(super) fn into_usage(self, parts: &[ParsedPart], pricing: &ModelPricing) -> UsageRecord {
        let (tokens, cost, cost_provenance, incomplete_cost) = self.pricing_details(parts, pricing);
        let has_rates = |model: &str| {
            let canonical = pricing.supplement.canonical_name(model).unwrap_or(model);
            let base = canonical
                .strip_suffix("-ultrafast")
                .or_else(|| canonical.strip_suffix("-fast"))
                .unwrap_or(canonical);
            pricing.resolve(base).is_some() || pricing.resolve(canonical).is_some()
        };
        let unknown_model = incomplete_cost
            && self.model != "Unattributed"
            && !has_rates(&self.model)
            && !has_rates(&format!("{}/{}", self.provider_id, self.model));

        UsageRecord {
            timestamp: self.timestamp,
            model: self.model,
            tokens: tokens.total,
            cache_usage: tokens.cache_complete.then_some((
                tokens.breakdown.cache_read,
                tokens
                    .breakdown
                    .input
                    .saturating_add(tokens.breakdown.cache_read)
                    .saturating_add(tokens.breakdown.cache_write_5m)
                    .saturating_add(tokens.breakdown.cache_write_1h)
                    .saturating_add(tokens.breakdown.cache_write_12h),
            )),
            cost,
            cost_provenance,
            incomplete_cost,
            unknown_model,
        }
    }
}

/// Numeric billing fields only; never retains a message's text or authentication data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct OpenCodeUsageEvent {
    pub(super) message: ParsedMessage,
    pub(super) parts: Vec<ParsedPart>,
}

impl OpenCodeUsageEvent {
    pub(super) fn key(&self) -> (&str, &str) {
        (&self.message.session_id, &self.message.message_id)
    }

    pub(super) fn event_key(&self) -> Result<String, serde_json::Error> {
        serde_json::to_vec(&self.key()).map(|key| crate::hashing::sha256_hex(&key))
    }

    pub(super) fn merge_duplicate(&mut self, mut candidate: Self) {
        if self.same_request(&candidate) {
            // Simultaneous copies have no reliable revision order. Preserve raw token evidence,
            // especially an explicit conflict, independently of the recorded fee.
            if candidate.token_quality() > self.token_quality() {
                std::mem::swap(self, &mut candidate);
            }
            if let Some(fee) = self.fee_from(&candidate) {
                self.message.retained_fee = Some(fee);
            }
        } else {
            // A key collision is not evidence that money belongs to the other request.
            let quality = |event: &Self| {
                (
                    event.recorded_fee().map_or(0, RecordedFee::rank),
                    event.token_quality(),
                )
            };
            if quality(&candidate) > quality(self) {
                *self = candidate;
            }
        }
    }

    pub(super) fn merge_retained(&self, retained: &Self) -> Option<Self> {
        if !self.same_request(retained) {
            return None;
        }
        // Current token facts supersede old ones, including a reported zero with nonzero buckets.
        // An empty copy does not supersede an earlier snapshot containing usage.
        if !self.tokens().has_usage() && retained.tokens().has_usage() {
            let mut merged = retained.clone();
            if let Some(fee) = retained.fee_from(self) {
                merged.message.retained_fee = Some(fee);
            }
            return Some(merged);
        }
        let fee = self.fee_from(retained)?;
        let mut merged = self.clone();
        merged.message.retained_fee = Some(fee);
        Some(merged)
    }

    fn same_request(&self, other: &Self) -> bool {
        self.key() == other.key()
            && self.message.timestamp == other.message.timestamp
            && self.message.provider_id == other.message.provider_id
            && self.message.model == other.message.model
    }

    fn tokens(&self) -> ParsedTokens {
        self.message.usage_tokens(&self.parts)
    }

    fn token_quality(&self) -> (bool, u64, bool) {
        let tokens = self.tokens();
        // Individual steps can disagree with their buckets even if the aggregate happens to match.
        let conflict = !tokens.totals_match()
            || self
                .parts
                .iter()
                .any(|part| part.tokens.is_some_and(|tokens| !tokens.totals_match()));
        (conflict, tokens.total, tokens.cache_complete)
    }

    fn recorded_fee(&self) -> Option<RecordedFee> {
        if let StoredCost::Exact(cost) = self.message.cost {
            return Some(RecordedFee::Message(cost));
        }
        self.message.retained_fee.or_else(|| {
            let (amount, _, incomplete) = cost_from_parts(&self.parts, |_| None);
            Some(RecordedFee::Steps {
                amount: amount.filter(|amount| amount.is_finite())?,
                complete: !incomplete && self.message.tokens.is_none_or(ParsedTokens::totals_match),
            })
        })
    }

    fn fee_from(&self, other: &Self) -> Option<RecordedFee> {
        let mut fee = other.recorded_fee()?;
        if let RecordedFee::Steps { complete, .. } = &mut fee {
            if *complete {
                let current = self.tokens();
                let original = other.tokens();
                // Exact step amounts remain true, but do not prove coverage of changed tokens.
                *complete = current.total == original.total
                    && current.breakdown == original.breakdown
                    && self.message.tokens.is_none_or(ParsedTokens::totals_match);
            }
        }
        (fee.rank() > self.recorded_fee().map_or(0, RecordedFee::rank)).then_some(fee)
    }

    pub(super) fn into_usage(self, pricing: &ModelPricing) -> UsageRecord {
        self.message.into_usage(&self.parts, pricing)
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct ParsedTokens {
    breakdown: TokenBreakdown,
    total: u64,
    #[serde(default)]
    cache_complete: bool,
}

impl ParsedTokens {
    fn has_usage(self) -> bool {
        self.total > 0 || self.breakdown.total_tokens() > 0
    }

    fn totals_match(self) -> bool {
        self.total == self.breakdown.total_tokens()
    }

    fn saturating_add(self, other: Self) -> Self {
        Self {
            cache_complete: (self.cache_complete || !self.has_usage())
                && (other.cache_complete || !other.has_usage()),
            breakdown: TokenBreakdown {
                input: self.breakdown.input.saturating_add(other.breakdown.input),
                cache_write_5m: self
                    .breakdown
                    .cache_write_5m
                    .saturating_add(other.breakdown.cache_write_5m),
                cache_write_1h: self
                    .breakdown
                    .cache_write_1h
                    .saturating_add(other.breakdown.cache_write_1h),
                cache_write_12h: self
                    .breakdown
                    .cache_write_12h
                    .saturating_add(other.breakdown.cache_write_12h),
                cache_read: self
                    .breakdown
                    .cache_read
                    .saturating_add(other.breakdown.cache_read),
                output: self.breakdown.output.saturating_add(other.breakdown.output),
                speed: match (self.breakdown.speed, other.breakdown.speed) {
                    (crate::pricing::RequestSpeed::Ultrafast, _)
                    | (_, crate::pricing::RequestSpeed::Ultrafast) => {
                        crate::pricing::RequestSpeed::Ultrafast
                    }
                    (crate::pricing::RequestSpeed::Fast, _)
                    | (_, crate::pricing::RequestSpeed::Fast) => crate::pricing::RequestSpeed::Fast,
                    _ => crate::pricing::RequestSpeed::Standard,
                },
            },
            total: self.total.saturating_add(other.total),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum StoredCost {
    Missing,
    Invalid,
    Exact(f64),
}

/// Only fees reported by OpenCode, never estimates. A step subtotal is not a message-wide fee.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum RecordedFee {
    Message(f64),
    Steps { amount: f64, complete: bool },
}

impl RecordedFee {
    fn rank(self) -> u8 {
        match self {
            Self::Message(_) => 3,
            Self::Steps { complete: true, .. } => 2,
            Self::Steps {
                complete: false, ..
            } => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) struct ParsedPart {
    tokens: Option<ParsedTokens>,
    cost: StoredCost,
}

pub(super) fn parse_message(
    session_id: String,
    message_id: String,
    column_timestamp: Option<i64>,
    value: &Value,
) -> Option<ParsedMessage> {
    if value.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let provider_id = provider_id(value)?;
    if !HOSTED_PROVIDER_IDS.contains(&provider_id.as_str()) {
        return None;
    }
    let timestamp = column_timestamp
        .and_then(timestamp_from_number)
        .or_else(|| {
            value
                .pointer("/time/created")
                .and_then(timestamp_from_value)
        })
        .or_else(|| value.get("time_created").and_then(timestamp_from_value))?;
    let model = model_id(value).unwrap_or_else(|| "Unattributed".into());
    Some(ParsedMessage {
        session_id,
        message_id,
        timestamp,
        provider_id,
        model,
        tokens: value.get("tokens").and_then(parse_tokens),
        cost: stored_cost(value, &["cost", "costUSD"]),
        retained_fee: None,
    })
}

pub(super) fn parse_part(value: &Value) -> Option<ParsedPart> {
    if !matches!(
        value.get("type").and_then(Value::as_str),
        Some("step-finish" | "step_finish")
    ) {
        return None;
    }
    Some(ParsedPart {
        tokens: value.get("tokens").and_then(parse_tokens),
        cost: stored_cost(value, &["cost", "costUSD"]),
    })
}

pub(super) fn provider_id(value: &Value) -> Option<String> {
    text_at(
        value,
        &[
            "/providerID",
            "/providerId",
            "/provider_id",
            "/model/providerID",
            "/model/providerId",
        ],
    )
}

pub(super) fn timestamp_from_value(value: &Value) -> Option<DateTime<Utc>> {
    finite_number(value)
        .and_then(|number| timestamp_from_number(number.trunc() as i64))
        .or_else(|| {
            value
                .as_str()
                .and_then(super::super::log_usage::parse_log_timestamp)
        })
}

pub(super) fn timestamp_from_number(value: i64) -> Option<DateTime<Utc>> {
    let milliseconds = if value.unsigned_abs() < EPOCH_MILLISECONDS_THRESHOLD as u64 {
        value.saturating_mul(1_000)
    } else {
        value
    };
    DateTime::from_timestamp_millis(milliseconds)
}

fn cost_from_parts(
    parts: &[ParsedPart],
    estimate: impl Fn(ParsedTokens) -> Option<f64>,
) -> (Option<f64>, CostProvenance, bool) {
    let mut total = 0.0;
    let mut has_cost = false;
    let mut estimated = false;
    let mut incomplete = false;
    for part in parts {
        match part.cost {
            StoredCost::Exact(cost) => {
                total += cost;
                has_cost = true;
            }
            StoredCost::Missing => {
                let Some(tokens) = part.tokens else {
                    continue;
                };
                if let Some(cost) = estimate(tokens) {
                    total += cost;
                    has_cost = true;
                    estimated = true;
                } else if tokens.has_usage() {
                    incomplete = true;
                }
            }
            StoredCost::Invalid => incomplete = true,
        }
    }
    (
        has_cost.then_some(total),
        if estimated {
            CostProvenance::Estimated
        } else {
            CostProvenance::Exact
        },
        incomplete,
    )
}

fn estimate_cost(
    pricing: &ModelPricing,
    provider_id: &str,
    model: &str,
    tokens: ParsedTokens,
    timestamp: DateTime<Utc>,
) -> Option<f64> {
    if tokens.total == 0 || model == "Unattributed" || !tokens.totals_match() {
        return None;
    }
    pricing
        .estimated_cost_at(model, tokens.breakdown, true, timestamp)
        .or_else(|| {
            pricing.estimated_cost_at(
                &format!("{provider_id}/{model}"),
                tokens.breakdown,
                true,
                timestamp,
            )
        })
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

fn model_id(value: &Value) -> Option<String> {
    text_at(
        value,
        &[
            "/modelID",
            "/modelId",
            "/model_id",
            "/model/modelID",
            "/model/modelId",
            "/model/id",
        ],
    )
}

fn text_at(value: &Value, pointers: &[&str]) -> Option<String> {
    pointers.iter().find_map(|pointer| {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .and_then(non_empty)
    })
}

fn parse_tokens(value: &Value) -> Option<ParsedTokens> {
    let object = value.as_object()?;
    let input = integer_at(object, &["input"]);
    let output = integer_at(object, &["output"]);
    let reasoning = integer_at(object, &["reasoning"]);
    let cache_read = value
        .pointer("/cache/read")
        .and_then(nonnegative_integer)
        .unwrap_or_default();
    let cache_write = value
        .pointer("/cache/write")
        .and_then(nonnegative_integer)
        .unwrap_or_default();
    let breakdown = TokenBreakdown {
        input,
        cache_write_5m: cache_write,
        cache_read,
        output: output.saturating_add(reasoning),
        ..TokenBreakdown::default()
    };
    Some(ParsedTokens {
        cache_complete: object.get("input").and_then(nonnegative_integer).is_some()
            && value
                .pointer("/cache/read")
                .and_then(nonnegative_integer)
                .is_some()
            && value
                .pointer("/cache/write")
                .and_then(nonnegative_integer)
                .is_some(),
        total: object
            .get("total")
            .and_then(nonnegative_integer)
            .unwrap_or_else(|| breakdown.total_tokens()),
        breakdown,
    })
}

fn integer_at(object: &Map<String, Value>, names: &[&str]) -> u64 {
    names
        .iter()
        .find_map(|name| object.get(*name).and_then(nonnegative_integer))
        .unwrap_or_default()
}

fn nonnegative_integer(value: &Value) -> Option<u64> {
    finite_number(value)
        .filter(|value| *value >= 0.0)
        .map(|value| value.min(MAX_TOKEN_VALUE).trunc() as u64)
}

fn stored_cost(value: &Value, names: &[&str]) -> StoredCost {
    let Some(value) = names.iter().find_map(|name| value.get(*name)) else {
        return StoredCost::Missing;
    };
    match finite_number(value) {
        Some(cost) if cost >= 0.0 => StoredCost::Exact(cost),
        _ => StoredCost::Invalid,
    }
}

fn finite_number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        .filter(|value| value.is_finite())
}

fn non_empty(value: impl AsRef<str>) -> Option<String> {
    let value = value.as_ref().trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod retained_speed_regressions {
    use super::*;

    #[test]
    fn retained_twelve_hour_writes_survive_part_merging_and_pricing() {
        let parsed = |writes| {
            serde_json::from_value::<ParsedTokens>(serde_json::json!({
                "breakdown": {"input": 0, "cache_write_5m": 0, "cache_write_1h": 0,
                    "cache_write_12h": writes, "cache_read": 0, "output": 0},
                "total": writes, "cache_usage": [0, writes], "cache_complete": true
            }))
            .unwrap()
        };
        let merged = parsed(400_000).saturating_add(parsed(600_000));
        let message = ParsedMessage {
            message_id: "m".into(),
            session_id: "s".into(),
            timestamp: "2026-07-10T10:00:00Z".parse().unwrap(),
            provider_id: "opencode".into(),
            model: "gpt-6.1-sol".into(),
            tokens: Some(merged),
            cost: StoredCost::Missing,
            retained_fee: None,
        };
        let usage = message.into_usage(&[], &crate::pricing::test_bundled_pricing());
        assert_eq!(usage.tokens, 1_000_000);
        assert_eq!(usage.cache_usage, Some((0, 1_000_000)));
        assert_eq!(usage.cost, Some(10.0));
    }

    #[test]
    fn undifferentiated_source_writes_do_not_invent_a_twelve_hour_ttl() {
        let parsed = parse_tokens(&serde_json::json!({
            "input": 10, "output": 20, "reasoning": 0,
            "cache": {"read": 30, "write": 40}
        }))
        .unwrap();
        assert_eq!(parsed.breakdown.cache_write_5m, 40);
        assert_eq!(parsed.breakdown.cache_write_12h, 0);
        assert_eq!(parsed.total, 100);
    }

    #[test]
    fn nested_legacy_speed_facts_reprice_but_recorded_cost_remains_authoritative() {
        let mut stored = serde_json::json!({
            "message": {
                "message_id": "m", "session_id": "s", "timestamp": "2026-07-10T10:00:00Z",
                "provider_id": "opencode", "model": "gpt-6-astra",
                "tokens": { "total": 110, "breakdown": {
                    "input": 100, "output": 10, "cache_read": 0,
                    "cache_write_5m": 0, "cache_write_1h": 0, "is_fast": true
                }},
                "cost": "Missing"
            },
            "parts": []
        });
        let pricing = crate::pricing::test_bundled_pricing();
        let legacy: OpenCodeUsageEvent = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(
            legacy.message.tokens.unwrap().breakdown.speed,
            crate::pricing::RequestSpeed::Fast
        );
        let fast_cost = legacy.into_usage(&pricing).cost.unwrap();
        stored["message"]["tokens"]["breakdown"]["speed"] = serde_json::json!("standard");
        let standard: OpenCodeUsageEvent = serde_json::from_value(stored.clone()).unwrap();
        let roundtrip = serde_json::to_value(&standard).unwrap();
        assert!(roundtrip["message"]["tokens"]["breakdown"]
            .get("is_fast")
            .is_none());
        let standard_cost = standard.into_usage(&pricing).cost.unwrap();
        assert!((fast_cost - standard_cost * 2.0).abs() < 1e-12);
        stored["message"]["tokens"]["breakdown"]["speed"] = serde_json::json!("ultrafast");
        let ultra: OpenCodeUsageEvent = serde_json::from_value(stored.clone()).unwrap();
        assert!((ultra.into_usage(&pricing).cost.unwrap() - standard_cost * 6.0).abs() < 1e-12);
        stored["message"]["model"] = serde_json::json!("unpriced-model");
        stored["message"]["cost"] = serde_json::json!({"Exact": 0.75});
        let exact: OpenCodeUsageEvent = serde_json::from_value(stored).unwrap();
        let usage = exact.into_usage(&pricing);
        assert_eq!(usage.tokens, 110);
        assert_eq!(usage.cost, Some(0.75));
        assert_eq!(usage.cost_provenance, CostProvenance::Exact);
        assert!(!usage.incomplete_cost);
    }
}
