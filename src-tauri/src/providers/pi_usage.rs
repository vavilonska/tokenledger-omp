use std::{
    fs,
    path::{Path, PathBuf},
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
    daily_usage::DailyUsageAccumulator,
    log_usage::{parse_log_timestamp, LogCacheError},
};

const LOG_CACHE_SCHEMA_VERSION: u8 = 5;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct PiUsageEvent {
    id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    timestamp: DateTime<Utc>,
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
    fn independent_cost(&self) -> Option<f64> {
        self.carried_cost.filter(|cost| *cost > 0.0)
    }

    fn merge_reported_cost(&self, retained: &Self) -> Option<Self> {
        if self.card_id == "codex" || self.independent_cost().is_some() {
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
    let home = home_directory();
    let directory = sessions_directory(
        env_text("PI_CODING_AGENT_SESSION_DIR").as_deref(),
        env_text("PI_CODING_AGENT_DIR").as_deref(),
        &home,
    );
    scan_directory_into(
        storage,
        &directory,
        now,
        pricing,
        card_id,
        account_identity,
        accumulator,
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
    let paths = discover_files(directory);
    let events = super::log_usage::retain_log_usage_with_evidence_merge(
        storage,
        "pi",
        account_identity.unwrap_or_default(),
        card_id,
        LOG_CACHE_SCHEMA_VERSION,
        1,
        &paths,
        parse_jsonl,
        |event: &PiUsageEvent| {
            super::log_usage::usage_event_key(&(
                &event.id,
                event.timestamp,
                &event.card_id,
                &event.model,
                event.id.is_none().then_some(&event.session_id),
            ))
        },
        |event| event.card_id == card_id,
        PiUsageEvent::merge_reported_cost,
    )?;

    let since = now
        .with_timezone(&Local)
        .date_naive()
        .checked_sub_days(Days::new(29))
        .unwrap_or(NaiveDate::MIN);
    Ok(aggregate_into(
        events,
        card_id,
        since,
        now,
        pricing,
        accumulator,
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

fn discover_files(directory: &Path) -> Vec<PathBuf> {
    let directory = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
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

fn parse_jsonl(content: &str) -> Vec<PiUsageEvent> {
    let mut session_id = None;
    let mut events = Vec::new();
    for line in content.lines() {
        if !line.contains("\"usage\"") {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                if value.get("type").and_then(Value::as_str) == Some("session") {
                    session_id = value.get("id").and_then(Value::as_str).map(str::to_owned);
                }
            }
            continue;
        }
        if let Some(mut event) = parse_line(line) {
            event.session_id = session_id.clone();
            events.push(event);
        }
    }
    events
}

fn parse_line(line: &str) -> Option<PiUsageEvent> {
    let object = serde_json::from_str::<Value>(line).ok()?;
    if object.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let timestamp = parse_log_timestamp(object.get("timestamp")?.as_str()?)?;
    let message = object.get("message")?.as_object()?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let card_id = mapped_card(message.get("provider")?.as_str()?)?;
    let usage = message.get("usage")?.as_object()?;
    let codex = card_id == "codex";
    let token_number = |key| {
        let value = usage.get(key)?;
        if codex {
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
    let cache_write_12h = if codex {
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
            if codex {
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
        && if codex {
            cache_usage.zip(output).is_some()
        } else {
            input.zip(output).is_some()
                && ["cacheRead", "cacheWrite"]
                    .into_iter()
                    .all(|key| !usage.contains_key(key) || token_number(key).is_some())
        };
    Some(PiUsageEvent {
        cache_usage,
        pricing_complete: Some(pricing_complete),
        codex_speed: codex.then(|| pi_codex_speed(message)).flatten(),
        session_id: None,
        id: object.get("id").and_then(Value::as_str).map(str::to_owned),
        timestamp,
        card_id: card_id.to_owned(),
        model: message
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned(),
        carried_cost,
        tokens,
        reported_total_tokens: total.unwrap_or_default(),
    })
}

fn pi_codex_speed(message: &serde_json::Map<String, Value>) -> Option<RequestSpeed> {
    let mut speed = None;
    for tier in ["serviceTier", "service_tier"]
        .into_iter()
        .filter_map(|key| message.get(key))
    {
        let reported = match tier.as_str()? {
            "default" | "standard" | "auto" => RequestSpeed::Standard,
            "priority" | "fast" => RequestSpeed::Fast,
            "ultrafast" => RequestSpeed::Ultrafast,
            _ => return None,
        };
        if speed.is_some_and(|previous| previous != reported) {
            return None;
        }
        speed = Some(reported);
    }
    speed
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
    events: Vec<PiUsageEvent>,
    card_id: &str,
    since: NaiveDate,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    accumulator: &mut DailyUsageAccumulator,
) -> bool {
    let mut contributed = false;
    for event in events {
        if event.card_id != card_id || event.timestamp > now {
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
mod tests {
    use std::{collections::HashMap, fs, path::Path};

    use chrono::{TimeZone, Utc};
    use tempfile::tempdir;

    use super::{aggregate_into, mapped_card, parse_line, scan_directory_into, sessions_directory};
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
            events,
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
            vec![event],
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
                events.to_vec(),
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
