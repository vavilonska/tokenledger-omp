use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::pricing::RequestSpeed;

/// Only numeric billing evidence is retained, never request/response content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecordedCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
    total: Option<f64>,
    valid: bool,
}

impl RecordedCost {
    pub(super) fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let mut valid = true;
        let mut number = |key| {
            object.get(key).and_then(|value| {
                let number = value
                    .as_f64()
                    .filter(|number| number.is_finite() && *number >= 0.0);
                valid &= number.is_some();
                number
            })
        };
        let input = number("input");
        let output = number("output");
        let cache_read = number("cacheRead");
        let cache_write = number("cacheWrite");
        let total = number("total");
        Some(Self {
            input,
            output,
            cache_read,
            cache_write,
            total,
            valid,
        })
    }

    fn buckets(&self) -> [Option<f64>; 4] {
        [self.input, self.output, self.cache_read, self.cache_write]
    }

    // Fork imports can strip the producer rates by writing an all-zero
    // cost. This supplies no counterevidence to a priced original.
    pub(super) fn zeroed(&self) -> bool {
        self.valid
            && self.total == Some(0.0)
            && self.buckets().into_iter().flatten().all(|v| v == 0.0)
    }

    // The producer's catalog may be unpriced. Only check its arithmetic, not its rates.
    fn is_consistent(&self, tokens: [u64; 4]) -> bool {
        let Some(total) = self.total.filter(|_| self.valid) else {
            return false;
        };
        let mut sum = 0.0;
        for (count, amount) in tokens.into_iter().zip(self.buckets()) {
            let Some(amount) = amount else {
                return false;
            };
            if count == 0 && amount != 0.0 {
                return false;
            }
            sum += amount;
        }
        (sum - total).abs() <= total * 1e-12
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SpeedEvidence {
    ExplicitTier,
    AssistantBranch,
    Omp1811Cost,
    Omp18132TerraCost,
    Omp18186LunaCost,
    Omp18222Codex62Cost,
    #[serde(alias = "omp19411_codex63_premium_requests")]
    Codex63PremiumRequests,
    Omp198Codex63Cost,
    HistoricalCodexCost,
}

pub(super) fn explicit_tier(value: &Value) -> Option<RequestSpeed> {
    match value {
        Value::Object(tiers) => tiers.get("openai").and_then(explicit_tier),
        Value::String(tier) => match tier.as_str() {
            "default" | "standard" | "auto" => Some(RequestSpeed::Standard),
            "priority" | "fast" => Some(RequestSpeed::Fast),
            "ultrafast" => Some(RequestSpeed::Ultrafast),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn resolve_speed(
    message: &Value,
    assistant: bool,
    branch: Option<Option<RequestSpeed>>,
    model: &str,
    tokens: [u64; 4],
    cost: Option<&RecordedCost>,
    usage: &Map<String, Value>,
) -> (Option<RequestSpeed>, Option<SpeedEvidence>, bool) {
    let camel = message.get("serviceTier");
    let snake = message.get("service_tier");
    // Presence of invalid or contradictory explicit metadata must not fall back to a branch.
    if camel.is_some() || snake.is_some() {
        let speed = match (camel, snake) {
            (Some(left), Some(right)) => {
                let left = explicit_tier(left);
                (left == explicit_tier(right)).then_some(left).flatten()
            }
            (Some(value), None) | (None, Some(value)) => explicit_tier(value),
            (None, None) => unreachable!(),
        };
        return (
            speed,
            speed.map(|_| SpeedEvidence::ExplicitTier),
            speed.is_none(),
        );
    }
    if let Some(branch) = branch.filter(|_| assistant) {
        return (
            branch,
            branch.map(|_| SpeedEvidence::AssistantBranch),
            branch.is_none(),
        );
    }
    cost.and_then(|cost| historical_speed(model, tokens, cost, usage))
        .map_or((None, None, false), |(speed, evidence)| {
            (Some(speed), Some(evidence), false)
        })
}

pub(super) fn astra_side_request_speed(
    event: &super::SessionUsageEvent,
    entry: &Value,
    usage: &Map<String, Value>,
    branch: Option<Option<RequestSpeed>>,
) -> Option<(RequestSpeed, SpeedEvidence)> {
    if !event.is_astra_63_side_request()
        || event.inherited_from_fork != Some(false)
        || entry["api"] != "openai-codex-responses"
        || !matches!(
            entry["stopReason"].as_str(),
            Some("stop" | "toolUse" | "length")
        )
        || matches!(branch, Some(None | Some(RequestSpeed::Ultrafast)))
        || usage.get("totalTokens")?.as_u64()? != event.total
        || event.total == 0
        || !event.has_complete_usage()
    {
        return None;
    }
    let counter = usage.get("premiumRequests")?.as_u64()?;
    let cost = event.recorded_cost.as_ref()?;
    let tokens = event.token_buckets();
    if !cost.is_consistent(tokens) {
        return None;
    }
    // OMP 19.8.2 and 19.8.4 explicit Codex tiers use these producer
    // USD/million rates even above 272k. A priority branch can run both
    // Standard jobs and Fast recaps: require the job's own two proofs.
    if matches!(
        entry["runtime"]["version"].as_str(),
        Some("19.8.2" | "19.8.4")
    ) && !cost.zeroed()
    {
        if event.cache_write != 0 {
            return None;
        }
        let speed = match_cost(tokens, cost, [([8.0, 40.0, 0.4, 0.0], Some(2.0), None)])?;
        return (counter == (speed == RequestSpeed::Fast) as u64)
            .then_some((speed, SpeedEvidence::Omp198Codex63Cost));
    }
    // A zero counter alone can only establish Standard without a
    // conflicting branch. An unpriced catalog cannot prove Fast.
    (counter == 0 && matches!(branch, None | Some(Some(RequestSpeed::Standard)))).then_some((
        RequestSpeed::Standard,
        SpeedEvidence::Codex63PremiumRequests,
    ))
}

fn historical_speed(
    model: &str,
    tokens: [u64; 4],
    cost: &RecordedCost,
    usage: &Map<String, Value>,
) -> Option<(RequestSpeed, SpeedEvidence)> {
    let has_all_tokens = || {
        ["input", "output", "cacheRead", "cacheWrite"]
            .into_iter()
            .all(|key| usage.get(key).and_then(Value::as_u64).is_some())
    };
    if matches!(model, "gpt-5.6-luna" | "gpt-5.6-sol" | "gpt-6-sol") {
        if !has_all_tokens() {
            return None;
        }
        return historical_codex_speed(model, tokens, cost)
            .map(|speed| (speed, SpeedEvidence::HistoricalCodexCost));
    }
    // Frozen producer USD/million buckets, NOT the mutable display pricing catalog.
    let is_codex_62 = matches!(model, "gpt-6.2-astra" | "gpt-6.2-sol");
    let (rates, evidence, priority, ultrafast) = if is_codex_62 {
        // OMP 18.22.2 models.db (openai-codex:0.169.x) and its bundled Codex
        // terminal-event handler: no long-context or time-based rates, free ordinary
        // writes, priority=2, and ultrafast=6 advertised only by Sol. Flex is not Standard.
        let (rates, ultrafast) = if model == "gpt-6.2-astra" {
            ([8.0, 40.0, 0.4, 0.0], None)
        } else {
            ([2.0, 10.0, 0.1, 0.0], Some(6.0))
        };
        (
            rates,
            SpeedEvidence::Omp18222Codex62Cost,
            Some(2.0),
            ultrafast,
        )
    } else if model == "gpt-6-luna" {
        // OMP 18.18.6 models.db confirms this exact ID's standard buckets.
        // Priority is listed, but its producer multiplier is unverified: infer Standard only.
        (
            [0.1, 0.5, 0.01, 0.0],
            SpeedEvidence::Omp18186LunaCost,
            None,
            None,
        )
    } else if model == "gpt-6.1-terra" {
        // OMP 18.13.2 models.db and bundled calculateCost confirm this exact Terra ID:
        // free ordinary cache writes, no long-context/time-based premium, priority=2.5.
        // Flex=0.5 is not Standard; ultrafast is rejected by the producer. Do not infer
        // aliases or unsupported tiers from today's API prices (whose Fast multiplier is 2).
        (
            [1.0, 5.0, 0.05, 0.0],
            SpeedEvidence::Omp18132TerraCost,
            Some(2.5),
            None,
        )
    } else {
        // Preserve the separately verified OMP 18.11 Sol/Astra producer semantics.
        // v18.11.0 packages/catalog/src/compat/rules/providers/openai-codex.kdl:
        // free writes, no API long-context surcharge, priority=2.5 / ultrafast=8.
        let model = model
            .strip_prefix("openai-codex/")
            .or_else(|| model.strip_prefix("openai/"))
            .unwrap_or(model);
        let rates = astra_or_sol_rates(model)?;
        (rates, SpeedEvidence::Omp1811Cost, Some(2.5), Some(8.0))
    };
    if is_codex_62 && (!has_all_tokens() || cost.buckets().iter().any(Option::is_none)) {
        return None;
    }
    let speed = match_cost(tokens, cost, [(rates, priority, ultrafast)])?;
    // A recorded premium count must agree, but it cannot replace bucket evidence.
    if is_codex_62
        && usage.get("premiumRequests").is_some_and(|reported| {
            reported.as_u64() != Some((speed != RequestSpeed::Standard) as u64)
        })
    {
        return None;
    }
    Some((speed, evidence))
}

fn astra_or_sol_rates(model: &str) -> Option<[f64; 4]> {
    match model {
        "gpt-6.1-sol" => Some([2.0, 10.0, 0.1, 0.0]),
        "gpt-6-astra" => Some([10.0, 50.0, 1.0, 0.0]),
        _ => None,
    }
}

/// Match retained producer prices as evidence of speed, not as display prices.
pub(super) fn historical_codex_speed(
    model: &str,
    tokens: [u64; 4],
    cost: &RecordedCost,
) -> Option<RequestSpeed> {
    if cost.buckets().iter().any(Option::is_none) {
        return None;
    }
    // A client catalog can lag pricing changes. Accept supported historical profiles
    // only when all matching profiles agree. See v18.22.2's openai-codex.kdl.
    let long = tokens[0]
        .saturating_add(tokens[2])
        .saturating_add(tokens[3])
        > 272_000;
    let profiles: &[[f64; 4]] = match model {
        "gpt-5.6-luna" if tokens[3] == 0 => &[
            [1.0, 6.0, 0.1, 0.0],
            [0.2, 1.2, 0.02, 0.0],
            [0.4, 1.8, 0.04, 0.0],
        ],
        "gpt-5.6-sol" if tokens[3] == 0 => &[
            [5.0, 30.0, 0.5, 0.0],
            [4.0, 20.0, 0.4, 0.0],
            [10.0, 45.0, 1.0, 0.0],
            [8.0, 30.0, 0.8, 0.0],
        ],
        "gpt-6-sol" => {
            return match_cost(tokens, cost, [([2.0, 10.0, 0.2, 0.0], Some(2.5), None)]);
        }
        "gpt-6-astra" | "gpt-6.1-sol" => {
            return match_cost(
                tokens,
                cost,
                [(astra_or_sol_rates(model)?, Some(2.5), Some(8.0))],
            );
        }
        _ => return None,
    };
    match_cost(
        tokens,
        cost,
        profiles
            .iter()
            .copied()
            .take(if long { profiles.len() } else { 2 })
            .flat_map(|rates| [(rates, Some(2.0), None), (rates, Some(2.5), None)]),
    )
}

fn match_cost(
    tokens: [u64; 4],
    cost: &RecordedCost,
    profiles: impl IntoIterator<Item = ([f64; 4], Option<f64>, Option<f64>)>,
) -> Option<RequestSpeed> {
    let total = cost.total.filter(|total| *total > 0.0)?;
    let recorded = cost.buckets();
    if !cost.valid
        || tokens
            .iter()
            .zip(recorded)
            .any(|(tokens, cost)| *tokens > 0 && cost.is_none())
    {
        return None;
    }
    let close = |left: f64, right: f64| {
        (left - right).abs() <= 1e-12_f64.max(left.abs().max(right.abs()) * 1e-8)
    };
    let mut matched = None;
    for (rates, priority, ultrafast) in profiles {
        for (speed, multiplier) in [
            (None, Some(0.5)), // Flex may otherwise masquerade as another profile's Standard.
            (Some(RequestSpeed::Standard), Some(1.0)),
            (Some(RequestSpeed::Fast), priority),
            (Some(RequestSpeed::Ultrafast), ultrafast),
        ] {
            let Some(multiplier) = multiplier else {
                continue;
            };
            let expected = std::array::from_fn::<_, 4, _>(|index| {
                tokens[index] as f64 * rates[index] * multiplier / 1_000_000.0
            });
            if !recorded.iter().zip(expected).all(|(recorded, expected)| {
                recorded.is_none_or(|recorded| close(recorded, expected))
            }) || !close(total, expected.iter().sum())
            {
                continue;
            }
            let speed = speed?;
            if matched.is_some_and(|previous| previous != speed) {
                return None;
            }
            matched = Some(speed);
        }
    }
    matched
}
