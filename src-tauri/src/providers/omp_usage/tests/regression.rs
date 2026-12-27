mod forks;
mod metering;
mod native_sessions;

use chrono::{DateTime, Days, Local};
use serde_json::{json, Value};

use super::*;
use crate::{
    models::UsageHistory,
    pricing::RequestSpeed,
    providers::{
        log_usage::{usage_event_key, LogFileFingerprint},
        omp_usage::{session::SessionUsageEvent, SESSION_CACHE_SCHEMA_VERSION},
    },
};

fn auxiliary(id: &str, input: u64, output: u64) -> Value {
    json!({"type":"model_usage", "id":id, "parentId":"fast", "purpose":"title",
        "timestamp":"2026-07-12T14:00:00Z", "provider":"openai-codex", "model":"gpt-6.1-sol",
        "usage":{"input":input,"output":output,"cacheRead":0,"cacheWrite":0,"reasoningTokens":50,
            "cost":{"input":input as f64 * 2.0 / 1_000_000.0,
                "output":output as f64 * 10.0 / 1_000_000.0,
                "total":(input as f64 * 2.0 + output as f64 * 10.0) / 1_000_000.0}}})
}

fn source_scan(
    storage: &Storage,
    home: &std::path::Path,
    identity: &str,
    pricing: &ModelPricing,
) -> (OmpScanOutcome, [UsageHistory; 3]) {
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    source_scan_at(storage, home, identity, pricing, now)
}

fn source_scan_at(
    storage: &Storage,
    home: &std::path::Path,
    identity: &str,
    pricing: &ModelPricing,
    now: DateTime<Utc>,
) -> (OmpScanOutcome, [UsageHistory; 3]) {
    let mut daily = DailyUsageAccumulator::default();
    let mut session = DailyUsageAccumulator::default();
    let mut weekly = DailyUsageAccumulator::default();
    let outcome = scan_sessions_into(
        storage,
        SessionSource {
            directory: &home.join("agent/sessions"),
            cache_key: "omp",
            identity_key: identity,
            label: "Oh My Pi",
            allowed_models: &[],
        },
        now,
        pricing,
        Some(now - chrono::Duration::hours(5)),
        Some(now - chrono::Duration::days(7)),
        &mut daily,
        &mut session,
        &mut weekly,
    )
    .unwrap();
    (
        outcome,
        [
            daily.build(now, "test"),
            session.build(now, "test"),
            weekly.build(now, "test"),
        ],
    )
}

fn legacy_values(events: &[SessionUsageEvent]) -> Value {
    let mut values = serde_json::to_value(events).unwrap();
    for value in values.as_array_mut().unwrap() {
        let value = value.as_object_mut().unwrap();
        for key in [
            "speed",
            "speed_evidence",
            "cost_recovery_allowed",
            "entry_kind",
            "purpose",
            "recorded_cost",
            "inherited_from_fork",
            "cache_usage",
        ] {
            value.remove(key);
        }
        value.insert("is_fast".into(), json!(true));
    }
    values
}

fn entry_key(value: &Value) -> Result<String, serde_json::Error> {
    let event: SessionUsageEvent = serde_json::from_value(value.clone())?;
    usage_event_key(&(
        "entry",
        event.id.as_deref().unwrap(),
        event.timestamp,
        &event.model,
    ))
}

#[test]
fn terra_schema_eight_reparse_corrects_retained_facts_and_deleted_source_periods() {
    for invalid_tier in [false, true] {
        let directory = tempdir().unwrap();
        let database = directory.path().join("terra.db");
        let storage = Storage::open(&database).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 10, 28, 8, 0, 0).unwrap();
        let calls: Vec<_> = [("standard", 1.0), ("priority", 2.5)]
            .into_iter()
            .map(|(id, multiplier)| {
                let mut call = json!({"type":"model_usage","id":id,
                    "timestamp":"2026-10-28T07:28:38.096Z",
                    "purpose":"task-completion-probe","provider":"openai-codex",
                    "model":"gpt-6.1-terra",
                    "usage":{"input":549,"output":31,"cacheRead":60544,"cacheWrite":0,
                        "totalTokens":61124,
                        "cost":{"input":0.000549 * multiplier,"output":0.000155 * multiplier,
                            "cacheRead":0.0030272 * multiplier,"cacheWrite":0,
                            "total":0.0037312 * multiplier}}});
                if invalid_tier {
                    call["serviceTier"] = json!("invalid-tier");
                }
                call
            })
            .collect();
        write_session(directory.path(), "terra.jsonl", &calls);
        let source = directory.path().join("agent/sessions/terra.jsonl");
        let mut old =
            serde_json::to_value(parse_jsonl(&fs::read_to_string(&source).unwrap())).unwrap();
        for event in old.as_array_mut().unwrap() {
            event["speed"] = Value::Null;
            event["speed_evidence"] = Value::Null;
        }
        storage
            .record_usage_events("omp", "account-a", 1, old.as_array().unwrap(), entry_key)
            .unwrap();
        let fingerprint =
            LogFileFingerprint::from_metadata(&fs::metadata(&source).unwrap()).unwrap();
        storage
            .save_log_events(
                "omp",
                &source,
                fingerprint.size,
                fingerprint.modified_nanos,
                &json!({"schema_version":8,"events":old}).to_string(),
            )
            .unwrap();
        let mut snapshots = Vec::new();
        for credits in [false, true] {
            let mut pricing = crate::pricing::test_bundled_pricing();
            pricing.codex_credit_mode = credits;
            let (outcome, histories) =
                source_scan_at(&storage, directory.path(), "account-a", &pricing, now);
            assert_eq!(outcome.events.len(), 2, "reparse must preserve event keys");
            for history in &histories {
                let period = history.today.as_ref().unwrap();
                assert_eq!(period.tokens, 122248);
                assert_eq!(period.estimate_complete, !invalid_tier);
                assert!(period.unknown_models.is_empty());
                if !invalid_tier {
                    assert!((period.estimated_cost_usd.unwrap() - 0.0111936).abs() < 1e-12);
                }
            }
            snapshots.push(serde_json::to_value(&histories).unwrap());
        }
        let retained: Vec<SessionUsageEvent> =
            storage.load_usage_events("omp", "account-a", 1).unwrap();
        assert_eq!(retained.len(), 2);
        for event in &retained {
            assert_eq!(
                event.speed,
                if invalid_tier {
                    None
                } else if event.id.as_deref() == Some("priority") {
                    Some(RequestSpeed::Fast)
                } else {
                    Some(RequestSpeed::Standard)
                }
            );
        }
        fs::remove_file(source).unwrap();
        drop(storage);
        let reopened = Storage::open(&database).unwrap();
        for (index, credits) in [false, true].into_iter().enumerate() {
            let mut pricing = crate::pricing::test_bundled_pricing();
            pricing.codex_credit_mode = credits;
            let (outcome, histories) =
                source_scan_at(&reopened, directory.path(), "account-a", &pricing, now);
            assert_eq!(outcome.events.len(), 2);
            assert_eq!(serde_json::to_value(&histories).unwrap(), snapshots[index]);
            assert!(
                !source_scan_at(&reopened, directory.path(), "account-b", &pricing, now)
                    .0
                    .included
            );
        }
    }
}

#[test]
fn sparse_orchestration_cache_reparses_schema_five_and_survives_sqlite_retention() {
    let pricing = crate::pricing::test_bundled_pricing();
    let cases = [
        (
            "input-output",
            json!({"input":3,"output":3}),
            None,
            Some((40, 163)),
        ),
        ("output-only", json!({"output":3000}), None, Some((40, 160))),
        ("empty-object", json!({}), None, Some((40, 160))),
        ("read-only", json!({"cacheRead":5}), None, Some((45, 165))),
        ("invalid-input", json!({"input":"3"}), None, None),
        ("invalid-read", json!({"cacheRead":-1}), None, None),
        ("not-object", Value::Null, None, None),
        ("missing-input", json!({}), Some("input"), None),
        ("missing-read", json!({}), Some("cacheRead"), None),
        ("missing-write", json!({}), Some("cacheWrite"), None),
    ];
    for (name, orchestration, missing, expected) in cases {
        let directory = tempdir().unwrap();
        let database = directory.path().join("sparse.db");
        let storage = Storage::open(&database).unwrap();
        let mut entry = json!({"type":"model_usage","id":name,
            "timestamp":"2026-07-12T14:00:00Z","provider":"openai-codex",
            "model":"gpt-6.1-sol","purpose":"title",
            "usage":{"input":100,"cacheRead":40,"cacheWrite":20,"cacheWrite1h":10,
                "output":9000,"orchestration":orchestration}});
        if let Some(missing) = missing {
            entry["usage"].as_object_mut().unwrap().remove(missing);
        }
        write_session(directory.path(), "sparse.jsonl", &[entry]);
        let source = directory.path().join("agent/sessions/sparse.jsonl");
        let events = parse_jsonl(&fs::read_to_string(&source).unwrap());
        let mut legacy = serde_json::to_value(&events).unwrap();
        for event in legacy.as_array_mut().unwrap() {
            event["cache_usage"] = Value::Null;
        }
        storage
            .record_usage_events(
                "omp",
                "sparse-account",
                1,
                legacy.as_array().unwrap(),
                entry_key,
            )
            .unwrap();
        let fingerprint =
            LogFileFingerprint::from_metadata(&fs::metadata(&source).unwrap()).unwrap();
        storage
            .save_log_events(
                "omp",
                &source,
                fingerprint.size,
                fingerprint.modified_nanos,
                &json!({"schema_version":5,"events":legacy}).to_string(),
            )
            .unwrap();
        let (outcome, histories) =
            source_scan(&storage, directory.path(), "sparse-account", &pricing);
        assert_eq!(
            outcome.events.len(),
            1,
            "{name}: reparse must not duplicate retained calls"
        );
        for history in &histories {
            let period = history.today.as_ref().unwrap();
            let model = &period.model_breakdown.as_ref().unwrap().models[0];
            assert_eq!(
                model.cache_read_tokens.zip(model.prompt_tokens),
                expected,
                "{name}"
            );
            for variant in model.variants.as_deref().unwrap_or_default() {
                assert_eq!(
                    variant.cache_read_tokens.zip(variant.prompt_tokens),
                    expected,
                    "{name}"
                );
            }
        }
        let dto = serde_json::to_value(&histories[0]).unwrap();
        let decoded: UsageHistory = serde_json::from_value(dto.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), dto);
        drop(storage);
        fs::remove_file(&source).unwrap();
        let reopened = Storage::open(&database).unwrap();
        let (retained, histories) =
            source_scan(&reopened, directory.path(), "sparse-account", &pricing);
        assert_eq!(
            retained.events.len(),
            1,
            "{name}: durable schema remains readable"
        );
        assert_eq!(
            serde_json::to_value(&histories[0]).unwrap(),
            dto,
            "{name}: deleted source"
        );
    }
}

#[test]
fn real_scanner_cache_buckets_include_orchestration_once_and_survive_retention() {
    let directory = tempdir().unwrap();
    let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
    let first = json!({"type":"model_usage","id":"cache-a","timestamp":"2026-07-12T14:00:00Z",
        "provider":"openai-codex","model":"gpt-6.1-sol","purpose":"title",
        "usage":{"input":100,"cacheRead":40,"cacheWrite":20,"cacheWrite1h":10,"output":900,
            "orchestration":{"input":10,"cacheRead":5,"output":20}}});
    let second = json!({"type":"model_usage","id":"cache-b","timestamp":"2026-07-11T14:00:00Z",
        "provider":"openai-codex","model":"gpt-6.1-sol","purpose":"title",
        "usage":{"input":900,"cacheRead":0,"cacheWrite":0,"output":1}});
    write_session(
        directory.path(),
        "cache.jsonl",
        &[first.clone(), first, second],
    );
    let pricing = crate::pricing::test_bundled_pricing();
    for retained in [false, true] {
        if retained {
            fs::remove_file(directory.path().join("agent/sessions/cache.jsonl")).unwrap();
        }
        let (outcome, histories) =
            source_scan(&storage, directory.path(), "cache-account", &pricing);
        assert_eq!(outcome.events.len(), 2);
        let daily = &histories[0];
        let today = daily.today.as_ref().unwrap();
        assert!(
            !today.estimate_complete,
            "unknown request speed must not hide cache usage"
        );
        let models = &today.model_breakdown.as_ref().unwrap().models;
        assert_eq!(
            (models[0].cache_read_tokens, models[0].prompt_tokens),
            (Some(45), Some(175))
        );
        let yesterday = &daily
            .yesterday
            .as_ref()
            .unwrap()
            .model_breakdown
            .as_ref()
            .unwrap()
            .models;
        assert_eq!(
            (yesterday[0].cache_read_tokens, yesterday[0].prompt_tokens),
            (Some(0), Some(900))
        );
        let models = &daily
            .last_30_days
            .as_ref()
            .unwrap()
            .model_breakdown
            .as_ref()
            .unwrap()
            .models;
        assert_eq!(
            (models[0].cache_read_tokens, models[0].prompt_tokens),
            (Some(45), Some(1_075))
        );
    }
}

#[test]
fn scanner_does_not_invent_cache_zeros_from_missing_buckets_or_deleted_legacy_sources() {
    let pricing = crate::pricing::test_bundled_pricing();
    for missing in ["input", "cacheRead", "cacheWrite"] {
        let directory = tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let mut event = auxiliary("cache-missing", 100, 1);
        event["usage"].as_object_mut().unwrap().remove(missing);
        write_session(directory.path(), "missing.jsonl", &[event]);
        let (_, histories) = source_scan(&storage, directory.path(), "cache-account", &pricing);
        let model = &histories[0]
            .today
            .as_ref()
            .unwrap()
            .model_breakdown
            .as_ref()
            .unwrap()
            .models[0];
        assert_eq!(model.cache_read_tokens, None, "{missing}");
        assert_eq!(model.prompt_tokens, None, "{missing}");
    }
    let directory = tempdir().unwrap();
    let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
    let raw = format!(
        "{{\"type\":\"session\",\"id\":\"legacy-session\"}}\n{}",
        auxiliary("legacy-cache", 100, 1)
    );
    let events = parse_jsonl(&raw);
    let mut legacy = serde_json::to_value(&events[0]).unwrap();
    legacy.as_object_mut().unwrap().remove("cache_usage");
    storage
        .record_usage_events("omp", "cache-account", 1, &[legacy], entry_key)
        .unwrap();
    let (_, histories) = source_scan(&storage, directory.path(), "cache-account", &pricing);
    let model = &histories[0]
        .today
        .as_ref()
        .unwrap()
        .model_breakdown
        .as_ref()
        .unwrap()
        .models[0];
    assert_eq!(model.cache_read_tokens, None);
    assert_eq!(model.prompt_tokens, None);
}

#[test]
fn parser_schema_refreshes_legacy_tier_without_rekeying_and_retains_repriceable_facts() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("cache.db");
    let storage = Storage::open(&database).unwrap();
    write_session(
        directory.path(),
        "auxiliary.jsonl",
        &[
            json!({"type":"service_tier_change","id":"fast","serviceTier":{"openai":"priority"}}),
            auxiliary("title-a", 279, 145),
            auxiliary("title-b", 270, 120),
        ],
    );
    let path = directory.path().join("agent/sessions/auxiliary.jsonl");
    let events = parse_jsonl(&fs::read_to_string(&path).unwrap());
    let legacy = legacy_values(&events);
    storage
        .record_usage_events("omp", "account-a", 1, legacy.as_array().unwrap(), entry_key)
        .unwrap();
    let fingerprint = LogFileFingerprint::from_metadata(&fs::metadata(&path).unwrap()).unwrap();
    storage
        .save_log_events(
            "omp",
            &path,
            fingerprint.size,
            fingerprint.modified_nanos,
            &json!({"schema_version":3,"events":legacy}).to_string(),
        )
        .unwrap();

    let mut pricing = crate::pricing::test_bundled_pricing();
    let (outcome, histories) = source_scan(&storage, directory.path(), "account-a", &pricing);
    assert_eq!(outcome.events.len(), 2);
    for history in histories {
        let period = history.last_30_days.unwrap();
        assert_eq!(period.tokens, 814);
        assert!(period.estimate_complete);
        assert!((period.estimated_cost_usd.unwrap() - 0.003748).abs() < 1e-12);
    }
    let retained: Vec<SessionUsageEvent> =
        storage.load_usage_events("omp", "account-a", 1).unwrap();
    assert_eq!(retained.len(), 2);
    assert!(retained
        .iter()
        .all(|event| event.speed == Some(RequestSpeed::Standard)));
    assert!(retained.iter().all(|event| event.recorded_cost.is_some()));
    assert!(
        !source_scan(&storage, directory.path(), "account-b", &pricing)
            .0
            .included
    );
    pricing.codex_credit_mode = true;
    let (credits, _) = source_scan(&storage, directory.path(), "account-a", &pricing);
    for (id, expected_api, expected_credits) in
        [("title-a", 0.002008, 0.0502), ("title-b", 0.00174, 0.0435)]
    {
        let event = retained
            .iter()
            .find(|event| event.id.as_deref() == Some(id))
            .unwrap();
        let tokens = crate::pricing::TokenBreakdown {
            input: event.input,
            output: event.output,
            speed: event.speed.unwrap(),
            ..crate::pricing::TokenBreakdown::default()
        };
        pricing.codex_credit_mode = false;
        let api = crate::providers::codex::local_usage::estimate_token_cost(
            &event.timestamp,
            &event.model,
            tokens,
            &pricing,
        )
        .unwrap();
        assert!((api - expected_api).abs() < 1e-12);
        pricing.codex_credit_mode = true;
        let credit_usd = crate::providers::codex::local_usage::estimate_token_cost(
            &event.timestamp,
            &event.model,
            tokens,
            &pricing,
        )
        .unwrap();
        assert!((credit_usd * 25.0 - expected_credits).abs() < 1e-12);
    }
    assert_eq!(credits.events.len(), 2);
    fs::remove_file(path).unwrap();
    drop(storage);
    let storage = Storage::open(&database).unwrap();
    let changed_pricing = ModelPricing::new(
        PricingSupplement::default(),
        PricingCatalog {
            entries: HashMap::from([("gpt-6.1-sol".into(), ModelRates::new(4.0, 20.0))]),
            ..PricingCatalog::default()
        },
        PricingCatalog::default(),
    );
    let (repriced, _) = source_scan(&storage, directory.path(), "account-a", &changed_pricing);
    assert_eq!(repriced.events.len(), 2);
    assert!(
        (repriced
            .events
            .iter()
            .map(|event| event.cost.unwrap())
            .sum::<f64>()
            - 0.007496)
            .abs()
            < 1e-12
    );
    assert!(
        !source_scan(&storage, directory.path(), "account-b", &changed_pricing)
            .0
            .included
    );
}

#[test]
fn source_less_legacy_boolean_preserves_anonymous_keys_ownership_and_unknown_tokens() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("cache.db");
    let storage = Storage::open(&database).unwrap();
    let mut anonymous = auxiliary("unused", 279, 145);
    anonymous.as_object_mut().unwrap().remove("id");
    write_session(
        directory.path(),
        "anonymous.jsonl",
        &[anonymous.clone(), anonymous],
    );
    let path = directory.path().join("agent/sessions/anonymous.jsonl");
    let mut events = parse_jsonl(&fs::read_to_string(&path).unwrap());
    crate::providers::omp_usage::session::normalize_anonymous_occurrences(&mut events);
    let legacy = legacy_values(&events);
    let anonymous_key = |value: &Value| -> Result<String, serde_json::Error> {
        let event: SessionUsageEvent = serde_json::from_value(value.clone())?;
        if event.anonymous_occurrence <= 1 {
            usage_event_key(&(&event.session_id, event.timestamp, &event.model))
        } else {
            usage_event_key(&(
                &event.session_id,
                event.timestamp,
                &event.model,
                event.anonymous_occurrence,
            ))
        }
    };
    storage
        .record_usage_events(
            "omp",
            "account-a",
            1,
            legacy.as_array().unwrap(),
            anonymous_key,
        )
        .unwrap();
    fs::remove_file(path).unwrap();
    drop(storage);
    let storage = Storage::open(&database).unwrap();
    let pricing = crate::pricing::test_bundled_pricing();
    let (outcome, histories) = source_scan(&storage, directory.path(), "account-a", &pricing);
    assert_eq!(outcome.events.len(), 2);
    assert!(outcome.events.iter().all(|event| event.cost.is_none()));
    for history in histories {
        let period = history.last_30_days.unwrap();
        assert_eq!(period.tokens, 848);
        assert!(!period.estimate_complete);
        assert!(period.estimated_cost_usd.is_none());
    }
    let retained: Vec<SessionUsageEvent> =
        storage.load_usage_events("omp", "account-a", 1).unwrap();
    assert_eq!(retained.len(), 2);
    assert!(retained.iter().all(|event| event.speed.is_none()));
    assert!(retained.iter().any(|event| event.anonymous_occurrence == 1));
    assert!(retained.iter().any(|event| event.anonymous_occurrence == 2));
    assert!(
        !source_scan(&storage, directory.path(), "account-b", &pricing)
            .0
            .included
    );
}

#[test]
fn zero_reported_total_is_partial_only_when_the_buckets_contain_usage() {
    let directory = tempdir().unwrap();
    let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
    let zero = json!({"type":"message","id":"cancelled","timestamp":"2026-07-12T14:00:00Z",
        "message":{"role":"assistant","provider":"openai-codex","model":"gpt-6.1-sol",
            "stopReason":"error","usage":{"input":0,"output":0,"totalTokens":0,"cost":{"total":0}}}});
    write_session(
        directory.path(),
        "zero.jsonl",
        &[auxiliary("paid", 279, 145), zero],
    );
    let (outcome, histories) = source_scan(
        &storage,
        directory.path(),
        "account-a",
        &crate::pricing::test_bundled_pricing(),
    );
    assert_eq!(outcome.events.len(), 1);
    for history in histories {
        let period = history.last_30_days.unwrap();
        assert_eq!(period.tokens, 424);
        assert!(period.estimate_complete);
        assert!(period.unknown_models.is_empty());
        assert!((period.estimated_cost_usd.unwrap() - 0.002008).abs() < 1e-12);
    }

    let mut conflict = auxiliary("zero-conflict", 20, 10);
    conflict["usage"]["totalTokens"] = json!(0);
    write_session(directory.path(), "conflict.jsonl", &[conflict]);
    let (outcome, histories) = source_scan(
        &storage,
        directory.path(),
        "account-a",
        &crate::pricing::test_bundled_pricing(),
    );
    assert_eq!(outcome.events.len(), 2);
    assert!(outcome
        .events
        .iter()
        .any(|event| event.total == 0 && event.cost.is_none()));
    for history in histories {
        let period = history.last_30_days.unwrap();
        assert_eq!(period.tokens, 424);
        assert!(!period.estimate_complete);
        assert!(period.unknown_models.is_empty());
        assert!((period.estimated_cost_usd.unwrap() - 0.002008).abs() < 1e-12);
    }
}

#[test]
fn scan_dto_distinguishes_unknown_speed_from_unknown_model_in_both_price_bases() {
    for (model, tier, unknown_model) in [
        ("gpt-6.1-sol", None, false),
        ("gpt-5.5", Some("ultrafast"), false),
        ("unknown-omp-model", Some("default"), true),
    ] {
        for credits in [false, true] {
            let directory = tempdir().unwrap();
            let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
            let mut call = message("unpriced", "2026-07-12T14:00:00Z");
            call["message"]["model"] = json!(model);
            match tier {
                Some(tier) => call["message"]["serviceTier"] = json!(tier),
                None => {
                    call["message"]
                        .as_object_mut()
                        .unwrap()
                        .remove("serviceTier");
                }
            }
            let mut pricing = crate::pricing::test_bundled_pricing();
            pricing.codex_credit_mode = credits;
            let expected_unknown = if unknown_model {
                json!([model])
            } else {
                json!([])
            };
            for mixed in [false, true] {
                let mut calls = vec![call.clone()];
                if mixed {
                    calls.push(auxiliary("paid", 279, 145));
                }
                write_session(directory.path(), "partial.jsonl", &calls);
                let (outcome, histories) =
                    source_scan(&storage, directory.path(), "account-a", &pricing);
                assert_eq!(outcome.events.len(), if mixed { 2 } else { 1 });
                for history in histories {
                    let dto = serde_json::to_value(history).unwrap();
                    assert_eq!(dto["unknownModels"], expected_unknown);
                    for key in ["today", "last30Days"] {
                        let period = &dto[key];
                        assert_eq!(period["tokens"], json!(if mixed { 604 } else { 180 }));
                        assert_eq!(period["estimateComplete"], json!(false));
                        assert_eq!(period["unknownModels"], expected_unknown);
                        if mixed {
                            assert!(
                                (period["estimatedCostUsd"].as_f64().unwrap() - 0.002008).abs()
                                    < 1e-12
                            );
                        } else {
                            assert_eq!(period["estimatedCostUsd"], Value::Null);
                        }
                    }
                    assert_eq!(dto["daily"][0]["estimateComplete"], json!(false));
                    assert_eq!(
                        dto["daily"][0]["tokens"],
                        json!(if mixed { 604 } else { 180 })
                    );
                }
            }
        }
    }
}

#[test]
fn orchestration_and_producer_long_context_reprice_from_retained_merged_buckets() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("cache.db");
    let storage = Storage::open(&database).unwrap();
    let mut reported = auxiliary("orchestration-reported", 5, 5);
    reported["usage"]["input"] = json!(2);
    reported["usage"]["output"] = json!(2);
    reported["usage"]["orchestration"] = json!({"input":3,"output":3});
    reported["usage"]["totalTokens"] = json!(10);
    let mut derived = reported.clone();
    derived["id"] = json!("orchestration-derived");
    derived["usage"]
        .as_object_mut()
        .unwrap()
        .remove("totalTokens");
    write_session(
        directory.path(),
        "producer.jsonl",
        &[reported, derived, auxiliary("long-context", 272_001, 1)],
    );
    for credits in [false, true] {
        let mut pricing = crate::pricing::test_bundled_pricing();
        pricing.codex_credit_mode = credits;
        let (outcome, histories) = source_scan(&storage, directory.path(), "account-a", &pricing);
        assert_eq!(outcome.events.len(), 3);
        let expected = if credits { 0.544132 } else { 1.088139 };
        for history in histories {
            let period = history.last_30_days.unwrap();
            assert_eq!(period.tokens, 272_022);
            assert!(period.estimate_complete);
            assert!((period.estimated_cost_usd.unwrap() - expected).abs() < 1e-12);
        }
    }
    fs::remove_file(directory.path().join("agent/sessions/producer.jsonl")).unwrap();
    drop(storage);
    let storage = Storage::open(&database).unwrap();
    let retained: Vec<SessionUsageEvent> =
        storage.load_usage_events("omp", "account-a", 1).unwrap();
    assert_eq!(retained.len(), 3);
    for event in retained
        .iter()
        .filter(|event| event.orchestration.is_some())
    {
        assert_eq!((event.input, event.output, event.total), (5, 5, 10));
        assert_eq!(event.speed, Some(RequestSpeed::Standard));
        assert!(event.has_complete_usage());
    }
    let (outcome, histories) = source_scan(
        &storage,
        directory.path(),
        "account-a",
        &crate::pricing::test_bundled_pricing(),
    );
    assert_eq!(outcome.events.len(), 3);
    for history in histories {
        let period = history.last_30_days.unwrap();
        assert_eq!(period.tokens, 272_022);
        assert!((period.estimated_cost_usd.unwrap() - 1.088139).abs() < 1e-12);
    }
}

#[test]
fn malformed_orchestration_with_explicit_tier_is_unpriced_not_unknown_model() {
    let directory = tempdir().unwrap();
    let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
    let mut malformed = message("malformed", "2026-07-12T14:00:00Z");
    malformed["message"]["model"] = json!("gpt-6.1-sol");
    malformed["message"]["usage"]["orchestration"] = json!({"input":"unknown"});
    write_session(directory.path(), "malformed.jsonl", &[malformed]);
    for credits in [false, true] {
        let mut pricing = crate::pricing::test_bundled_pricing();
        pricing.codex_credit_mode = credits;
        let (outcome, histories) = source_scan(&storage, directory.path(), "account-a", &pricing);
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].cost, None);
        for history in histories {
            let period = history.last_30_days.unwrap();
            assert_eq!(period.tokens, 180);
            assert!(!period.estimate_complete);
            assert_eq!(period.estimated_cost_usd, None);
            assert!(period.unknown_models.is_empty());
        }
    }
}

#[test]
fn only_explicit_memory_excludes_cost_without_losing_usage_in_both_price_bases() {
    for credits in [false, true] {
        let mut pricing = crate::pricing::test_bundled_pricing();
        pricing.codex_credit_mode = credits;
        for purpose in [
            Some("memory"),
            Some("title"),
            Some("cache-warm"),
            Some("other"),
            None,
        ] {
            for known_speed in [false, true] {
                let directory = tempdir().unwrap();
                let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
                let mut call = auxiliary("call", 279, 145);
                match purpose {
                    Some(purpose) => call["purpose"] = json!(purpose),
                    None => {
                        call.as_object_mut().unwrap().remove("purpose");
                    }
                }
                if !known_speed {
                    call["usage"].as_object_mut().unwrap().remove("cost");
                }
                // A forked copy must still be deduplicated before applying the exclusion.
                write_session(directory.path(), "purpose.jsonl", &[call.clone(), call]);
                let (outcome, histories) =
                    source_scan(&storage, directory.path(), "account-a", &pricing);
                let excluded = purpose == Some("memory");
                let expected = if excluded {
                    Some(0.0)
                } else {
                    known_speed.then_some(0.002008)
                };
                assert_eq!(outcome.events.len(), 1);
                assert_eq!(outcome.events[0].total, 424);
                if let Some(expected) = expected {
                    assert!((outcome.events[0].cost.unwrap() - expected).abs() < 1e-12);
                } else {
                    assert_eq!(outcome.events[0].cost, None);
                }
                for history in histories {
                    let period = history.last_30_days.unwrap();
                    assert_eq!(period.tokens, 424);
                    assert_eq!(period.estimate_complete, excluded || known_speed);
                    assert_eq!(period.estimated_cost_usd, outcome.events[0].cost);
                    assert!(period.unknown_models.is_empty());
                }
                let retained: Vec<SessionUsageEvent> =
                    storage.load_usage_events("omp", "account-a", 1).unwrap();
                assert_eq!(retained.len(), 1);
                assert_eq!(retained[0].purpose.as_deref(), purpose);
                assert_eq!(retained[0].recorded_cost.is_some(), known_speed);
                assert_eq!(retained[0].speed.is_some(), known_speed);
            }
        }
        let directory = tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let mut assistant = message("assistant", "2026-07-12T14:00:00Z");
        assistant["purpose"] = json!("memory");
        assistant["message"]["model"] = json!("gpt-6.1-sol");
        assistant["message"]
            .as_object_mut()
            .unwrap()
            .remove("serviceTier");
        write_session(directory.path(), "assistant.jsonl", &[assistant]);
        let (outcome, histories) = source_scan(&storage, directory.path(), "account-a", &pricing);
        assert_eq!(outcome.events[0].cost, None);
        for history in histories {
            let period = history.last_30_days.unwrap();
            assert_eq!(period.tokens, 180);
            assert!(!period.estimate_complete);
        }
    }
}

fn image_fixture(id: &str, model: &str, purpose: Option<&str>, total: u64) -> Value {
    json!({
        "type": "model_usage", "id": id, "timestamp": "2026-07-12T14:00:00Z",
        "provider": "openai-codex", "model": model, "purpose": purpose, "serviceTier": "default",
        "usage": {"input": total, "output": 0, "totalTokens": total}
    })
}

#[test]
fn omp_raw_image_usage_never_enters_retained_facts() {
    let directory = tempdir().unwrap();
    let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
    let pricing = crate::pricing::test_bundled_pricing();
    let observed = image_fixture("image", "gpt-image-2-codex", Some("image-gen"), 8500);
    let model_only = image_fixture("model-only", "gpt-image-2-codex", None, 848);
    let purpose_only = image_fixture("purpose-only", "gpt-6.1-sol", Some("image-gen"), 17);
    let similar_slug = "gpt-image-2-codex-text-fixture";
    let similar_model = image_fixture("similar", similar_slug, Some("title"), 13);
    let mut assistant = message("assistant", "2026-07-12T14:00:00Z");
    assistant["purpose"] = json!("image-gen");
    assistant["message"]["model"] = json!("gpt-6.1-sol");
    let mut foreign_model = observed.clone();
    foreign_model["id"] = json!("foreign-model");
    foreign_model["provider"] = json!("openai");
    let mut foreign_purpose = purpose_only.clone();
    foreign_purpose["id"] = json!("foreign-purpose");
    foreign_purpose["provider"] = json!("anthropic");
    write_session(
        directory.path(),
        "mixed.jsonl",
        &[
            observed,
            model_only,
            purpose_only,
            similar_model,
            assistant,
            auxiliary("title", 279, 145),
            foreign_model,
            foreign_purpose,
        ],
    );

    let (outcome, histories) = source_scan(&storage, directory.path(), "account-a", &pricing);
    assert!(outcome.included);
    assert_eq!(outcome.events.len(), 3);
    assert!(outcome
        .events
        .iter()
        .any(|event| event.model == similar_slug));
    for history in histories {
        let period = history.last_30_days.unwrap();
        assert_eq!(period.tokens, 617);
        assert_eq!(period.unknown_models, [similar_slug]);
    }
    let retained: Vec<SessionUsageEvent> =
        storage.load_usage_events("omp", "account-a", 1).unwrap();
    assert_eq!(retained.len(), 3);
    assert!(retained.iter().all(|event| !event.is_image_usage()));
    let path = fs::canonicalize(directory.path().join("agent/sessions/mixed.jsonl")).unwrap();
    let fingerprint = LogFileFingerprint::from_metadata(&fs::metadata(&path).unwrap()).unwrap();
    let cached = storage
        .load_log_events("omp", &path, fingerprint.size, fingerprint.modified_nanos)
        .unwrap()
        .unwrap();
    let cached: Value = serde_json::from_str(&cached).unwrap();
    assert_eq!(cached["events"].as_array().unwrap().len(), 3);

    let other = scan_sessions_into(
        &storage,
        SessionSource {
            directory: &directory.path().join("agent/sessions"),
            cache_key: "other-test-source",
            identity_key: "account-a",
            label: "Other test source",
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
    assert_eq!(other.events.len(), 6);
    assert_eq!(
        other
            .events
            .iter()
            .filter(|event| event.model == "gpt-image-2-codex")
            .count(),
        2
    );
    assert!(other
        .events
        .iter()
        .any(|event| event.model == "gpt-6.1-sol" && event.total == 17));
}

#[test]
fn omp_filters_cached_images_without_deleting_existing_ledger_facts() {
    let directory = tempdir().unwrap();
    let database = directory.path().join("cache.db");
    let storage = Storage::open(&database).unwrap();
    let pricing = crate::pricing::test_bundled_pricing();
    let live_path = directory.path().join("agent/sessions/live-cache.jsonl");
    let deleted_path = live_path.with_file_name("deleted-cache.jsonl");
    write_session(
        directory.path(),
        "live-cache.jsonl",
        &[
            auxiliary("live-title", 279, 145),
            image_fixture("live-image", "gpt-6.1-sol", Some("image-gen"), 250),
        ],
    );
    let live_events = parse_jsonl(&fs::read_to_string(&live_path).unwrap());
    // Re-parsing the raw file cannot recover the title; only the compatible cache can.
    write_session(directory.path(), "live-cache.jsonl", &[]);
    let fingerprint =
        LogFileFingerprint::from_metadata(&fs::metadata(&live_path).unwrap()).unwrap();
    let live_path = fs::canonicalize(live_path).unwrap();
    storage
        .save_log_events(
            "omp",
            &live_path,
            fingerprint.size,
            fingerprint.modified_nanos,
            &json!({"schema_version": SESSION_CACHE_SCHEMA_VERSION, "events": live_events})
                .to_string(),
        )
        .unwrap();

    write_session(
        directory.path(),
        "deleted-cache.jsonl",
        &[
            image_fixture("deleted-image", "gpt-image-2-codex", None, 450),
            auxiliary("deleted-title", 270, 120),
            image_fixture("ledger-image", "gpt-image-2-codex", None, 350),
        ],
    );
    let events = parse_jsonl(&fs::read_to_string(&deleted_path).unwrap());
    let legacy_ledger = legacy_values(&events[2..]);
    storage
        .record_usage_events("omp", "", 1, legacy_ledger.as_array().unwrap(), entry_key)
        .unwrap();
    let mut deleted_cache = serde_json::to_value(&events[..2]).unwrap();
    let deleted_image = deleted_cache[0].as_object_mut().unwrap();
    deleted_image.remove("entry_kind");
    deleted_image.remove("purpose");
    storage
        .save_log_events(
            "omp",
            &deleted_path,
            0,
            0,
            &json!({"schema_version":8, "events":deleted_cache}).to_string(),
        )
        .unwrap();
    fs::remove_file(deleted_path).unwrap();

    let assert_scan = |storage: &Storage| {
        let (outcome, histories) = source_scan(storage, directory.path(), "", &pricing);
        assert!(outcome.included);
        assert_eq!(outcome.events.len(), 2, "only titles contribute requests");
        for history in histories {
            let period = history.last_30_days.unwrap();
            assert_eq!(period.tokens, 814);
            assert!(period.unknown_models.is_empty());
            assert!(period.estimate_complete);
            assert!((period.estimated_cost_usd.unwrap() - 0.003748).abs() < 1e-12);
        }
        let retained: Vec<SessionUsageEvent> = storage.load_usage_events("omp", "", 1).unwrap();
        let mut retained_ids: Vec<_> = retained
            .iter()
            .filter_map(|event| event.id.as_deref())
            .collect();
        retained_ids.sort_unstable();
        assert_eq!(
            retained_ids,
            ["deleted-title", "ledger-image", "live-title"]
        );
    };
    assert_scan(&storage);
    fs::remove_file(&live_path).unwrap();
    storage.remove_log_events("omp", &live_path).unwrap();
    drop(storage);
    assert_scan(&Storage::open(&database).unwrap());
}

#[test]
fn conflicting_totals_are_unpriced_on_source_and_ledger_replay_in_both_bases() {
    let now = Utc.with_ymd_and_hms(2026, 12, 4, 15, 0, 0).unwrap();
    for (input, total, tier, expected_speed, expected_cost) in [
        (100, 200, None, None, None),
        (100, 200, Some("priority"), Some(RequestSpeed::Fast), None),
        (
            u64::MAX,
            u64::MAX,
            Some("standard"),
            Some(RequestSpeed::Standard),
            None,
        ),
        (100, 170, None, Some(RequestSpeed::Standard), Some(0.000045)),
    ] {
        let directory = tempdir().unwrap();
        let home = directory.path();
        let database = home.join("cache.db");
        let storage = Storage::open(&database).unwrap();
        let input_cost = input as f64 * 0.2 / 1_000_000.0;
        let mut call = json!({
            "type":"model_usage", "id":"title", "purpose":"title",
            "timestamp":"2026-12-04T14:00:00Z", "provider":"openai-codex", "model":"gpt-5.6-luna",
            "usage":{"input":input, "output":20, "cacheRead":50, "cacheWrite":0, "totalTokens":total,
                "cost":{"input":input_cost, "output":0.000024, "cacheRead":0.000001,
                    "cacheWrite":0, "total":input_cost + 0.000025}}
        });
        if let Some(tier) = tier {
            call["serviceTier"] = json!(tier);
        }
        write_session(home, "usage.jsonl", &[call]);
        let assert_usage = |storage: &Storage| {
            for credits in [false, true] {
                let mut pricing = crate::pricing::test_bundled_pricing();
                pricing.codex_credit_mode = credits;
                let (outcome, histories) =
                    source_scan_at(storage, home, "account-a", &pricing, now);
                let assert_cost = |cost: Option<f64>| match expected_cost {
                    Some(expected) => assert!((cost.unwrap() - expected).abs() < 1e-12),
                    None => assert_eq!(cost, None),
                };
                assert_eq!(outcome.events.len(), 1);
                assert_eq!(outcome.events[0].total, total);
                assert_cost(outcome.events[0].cost);
                for history in histories {
                    let period = history.last_30_days.unwrap();
                    assert_eq!(period.tokens, total);
                    assert_eq!(period.estimate_complete, expected_cost.is_some());
                    assert!(period.unknown_models.is_empty());
                    assert_cost(period.estimated_cost_usd);
                }
            }
        };
        assert_usage(&storage);

        let path = fs::canonicalize(home.join("agent/sessions/usage.jsonl")).unwrap();
        fs::remove_file(&path).unwrap();
        storage.remove_log_events("omp", &path).unwrap();
        let mut retained: Vec<SessionUsageEvent> =
            storage.load_usage_events("omp", "account-a", 1).unwrap();
        assert_eq!(retained[0].speed, expected_speed);
        if expected_cost.is_some() {
            // Replay can recover from complete producer cost with the newer parser's proof.
            retained[0].speed = None;
            retained[0].speed_evidence = None;
            let event = serde_json::to_value(&retained[0]).unwrap();
            storage
                .record_usage_events("omp", "account-a", 1, &[event], entry_key)
                .unwrap();
        }
        drop(storage);
        assert_usage(&Storage::open(&database).unwrap());
    }
}

#[test]
fn public_v11_unknown_tier_requires_the_source_to_recover() {
    let now = Utc.with_ymd_and_hms(2026, 12, 4, 15, 0, 0).unwrap();
    let timestamp = "2026-12-04T14:00:00Z";
    let account = "account-a";
    let model = "gpt-5.6-luna";
    let id = "abc01234";
    let response_id = "resp_legacy_tier";
    for (source_present, conflict) in [(false, true), (true, true), (true, false)] {
        let directory = tempdir().unwrap();
        let home = directory.path();
        let database = home.join("cache.db");
        let storage = Storage::open(&database).unwrap();
        let mut call = json!({
            "type":"message", "id":id, "timestamp":timestamp,
            "message":{"role":"assistant", "provider":"openai-codex", "model":model,
                "responseId":response_id,
                "usage":{"input":100, "output":20, "cacheRead":50, "cacheWrite":0,
                    "totalTokens":170, "cost":{"input":0.00002, "output":0.000024,
                        "cacheRead":0.000001, "cacheWrite":0.0, "total":0.000045}}}
        });
        if conflict {
            call["message"]["serviceTier"] = json!("default");
            call["message"]["service_tier"] = json!("priority");
        }
        write_session(home, "legacy-tier.jsonl", &[call]);
        let source = fs::canonicalize(home.join("agent/sessions/legacy-tier.jsonl")).unwrap();

        // 29b66e9's assistant parser wrote this same v1 fact for both journals. It
        // retained the cost buckets, but neither a conflict nor a missing tier left evidence.
        let legacy = json!({
            "id":id, "response_id":response_id, "session_id":"session",
            "inherited_from_fork":false, "anonymous_occurrence":0,
            "timestamp":timestamp, "model":model, "input":100, "output":20, "cache_read":50,
            "cache_write":0, "cache_write_1h":0, "cache_write_12h":0,
            "incomplete_cache_write":false, "total":170, "cache_usage":[50,150],
            "speed":null, "entry_kind":"message", "purpose":null, "orchestration":null,
            "recorded_cost":{"input":0.00002, "output":0.000024, "cache_read":0.000001,
                "cache_write":0.0, "total":0.000045, "valid":true},
            "speed_evidence":null
        });
        storage
            .record_usage_events("omp", account, 1, std::slice::from_ref(&legacy), |_| {
                usage_event_key(&("response", response_id))
            })
            .unwrap();
        if source_present {
            let fingerprint =
                LogFileFingerprint::from_metadata(&fs::metadata(&source).unwrap()).unwrap();
            storage
                .save_log_events(
                    "omp",
                    &source,
                    fingerprint.size,
                    fingerprint.modified_nanos,
                    &json!({"schema_version":11,
                        "identity_hash":crate::hashing::sha256_hex(account.as_bytes()),
                        "events":[legacy]})
                    .to_string(),
                )
                .unwrap();
        } else {
            fs::remove_file(source).unwrap();
        }
        drop(storage);
        let reopened = Storage::open(&database).unwrap();

        let priced = source_present && !conflict;
        for credits in [false, true] {
            let mut pricing = crate::pricing::test_bundled_pricing();
            pricing.codex_credit_mode = credits;
            let (outcome, histories) = source_scan_at(&reopened, home, account, &pricing, now);
            let assert_cost = |cost: Option<f64>| {
                if priced {
                    assert!((cost.unwrap() - 0.000045).abs() < 1e-12);
                } else {
                    assert_eq!(cost, None);
                }
            };
            assert_eq!(outcome.events.len(), 1);
            assert_eq!(outcome.events[0].total, 170);
            assert_cost(outcome.events[0].cost);
            for history in histories {
                let period = history.last_30_days.unwrap();
                assert_eq!(period.tokens, 170);
                assert_eq!(period.estimate_complete, priced);
                assert!(period.unknown_models.is_empty());
                assert_cost(period.estimated_cost_usd);
            }
        }
        let retained: Vec<SessionUsageEvent> =
            reopened.load_usage_events("omp", account, 1).unwrap();
        assert_eq!(retained.len(), 1);
        let event = &retained[0];
        assert_eq!(event.id.as_deref(), Some(id));
        assert_eq!(event.response_id.as_deref(), Some(response_id));
        assert_eq!(event.session_id.as_deref(), Some("session"));
        assert_eq!(event.speed, priced.then_some(RequestSpeed::Standard));
    }
}

#[test]
fn explicit_cache_write_ttls_survive_schema_refresh_retention_and_memory_exclusion() {
    let directory = tempdir().unwrap();
    let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
    let mut call = auxiliary("writes", 1_000, 0);
    call["serviceTier"] = json!("default");
    call["usage"]["cacheRead"] = json!(4_000);
    call["usage"]["cacheWrite"] = json!(7_000);
    call["usage"]["cacheWrite12h"] = json!(4_000);
    write_session(directory.path(), "writes.jsonl", &[call.clone()]);
    let path = directory.path().join("agent/sessions/writes.jsonl");
    let fingerprint = LogFileFingerprint::from_metadata(&fs::metadata(&path).unwrap()).unwrap();
    let mut old = serde_json::to_value(parse_jsonl(&fs::read_to_string(&path).unwrap())).unwrap();
    old[0].as_object_mut().unwrap().remove("cache_write_12h");
    storage
        .save_log_events(
            "omp",
            &path,
            fingerprint.size,
            fingerprint.modified_nanos,
            &json!({"schema_version":6,"events":old}).to_string(),
        )
        .unwrap();
    let mut pricing = crate::pricing::test_bundled_pricing();
    let (_, histories) = source_scan(&storage, directory.path(), "account-a", &pricing);
    for history in histories {
        let period = history.last_30_days.unwrap();
        assert_eq!(period.tokens, 12_000);
        assert!((period.estimated_cost_usd.unwrap() - 0.0299).abs() < 1e-12);
    }
    fs::remove_file(&path).unwrap();
    let retained: Vec<SessionUsageEvent> =
        storage.load_usage_events("omp", "account-a", 1).unwrap();
    assert_eq!(retained[0].cache_write_12h, 4_000);
    assert_eq!(retained[0].cache_usage, Some((4_000, 12_000)));
    pricing.codex_credit_mode = true;
    let (_, histories) = source_scan(&storage, directory.path(), "account-a", &pricing);
    for history in histories {
        assert!((history.last_30_days.unwrap().estimated_cost_usd.unwrap() - 0.0164).abs() < 1e-12);
    }
    call["id"] = json!("memory-writes");
    call["purpose"] = json!("memory");
    write_session(directory.path(), "memory.jsonl", &[call.clone()]);
    call["id"] = json!("invalid-writes");
    call["purpose"] = json!("title");
    call["usage"]["cacheWrite1h"] = json!(3_001);
    write_session(directory.path(), "invalid.jsonl", &[call]);
    let (outcome, histories) = source_scan(&storage, directory.path(), "account-a", &pricing);
    assert_eq!(
        outcome
            .events
            .iter()
            .filter(|event| event.cost == Some(0.0))
            .count(),
        1
    );
    assert_eq!(
        outcome
            .events
            .iter()
            .filter(|event| event.cost.is_none())
            .count(),
        1
    );
    for history in histories {
        let period = history.last_30_days.unwrap();
        assert_eq!(period.tokens, 36_000);
        assert!(!period.estimate_complete);
        assert!((period.estimated_cost_usd.unwrap() - 0.0164).abs() < 1e-12);
    }
}

#[test]
fn omp_last_thirty_days_include_today_and_twenty_nine_prior_local_dates() {
    let directory = tempdir().unwrap();
    let storage = Storage::open(&directory.path().join("usage.db")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let today = now.with_timezone(&Local).date_naive();
    let entries: Vec<_> = [29, 30]
        .into_iter()
        .map(|days| {
            let mut event = auxiliary(&format!("day-{days}"), 100, 0);
            let date = today.checked_sub_days(Days::new(days)).unwrap();
            event["timestamp"] = json!(date
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_local_timezone(Local)
                .earliest()
                .unwrap()
                .to_utc()
                .to_rfc3339());
            event
        })
        .collect();
    write_session(directory.path(), "boundary.jsonl", &entries);
    let (outcome, histories) = source_scan(
        &storage,
        directory.path(),
        "account-a",
        &crate::pricing::test_bundled_pricing(),
    );
    assert_eq!(outcome.events.len(), 2);
    assert_eq!(histories[0].last_30_days.as_ref().unwrap().tokens, 100);
    assert_eq!(histories[0].daily.len(), 1);
}

#[test]
fn luna_schema_nine_reparse_preserves_identity_and_prices_titles_after_source_deletion() {
    for (source_present, invalid_tier) in [(true, false), (true, true), (false, false)] {
        let directory = tempdir().unwrap();
        let database = directory.path().join("luna.db");
        let storage = Storage::open(&database).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 11, 10, 8, 0, 0).unwrap();
        let calls: Vec<_> = [
            ("first", 511, 83, 0.0000511, 0.0000415, 0.0000926),
            ("second", 420, 52, 0.000042, 0.000026, 0.000068),
        ]
        .into_iter()
        .map(|(id, input, output, input_cost, output_cost, total_cost)| {
            let mut call = json!({"type":"model_usage","id":id,"purpose":"title",
                "timestamp":"2026-11-10T07:28:38.096Z",
                "provider":"openai-codex","model":"gpt-6-luna",
                "usage":{"input":input,"output":output,"cacheRead":0,"cacheWrite":0,
                    "totalTokens":input + output,"reasoningTokens":50,
                    "cost":{"input":input_cost,"output":output_cost,"cacheRead":0,
                        "cacheWrite":0,"total":total_cost}}});
            if invalid_tier {
                call["serviceTier"] = json!("invalid-tier");
            }
            call
        })
        .collect();
        // Repeated source rows must not change durable request identity or token totals.
        write_session(
            directory.path(),
            "luna.jsonl",
            &[calls[0].clone(), calls[1].clone(), calls[0].clone()],
        );
        let source = directory.path().join("agent/sessions/luna.jsonl");
        let mut old =
            serde_json::to_value(parse_jsonl(&fs::read_to_string(&source).unwrap())).unwrap();
        for event in old.as_array_mut().unwrap() {
            event["speed"] = Value::Null;
            event["speed_evidence"] = Value::Null;
        }
        let mut original_keys: Vec<_> = old
            .as_array()
            .unwrap()
            .iter()
            .map(|event| entry_key(event).unwrap())
            .collect();
        original_keys.sort();
        original_keys.dedup();
        storage
            .record_usage_events("omp", "account-a", 1, old.as_array().unwrap(), entry_key)
            .unwrap();
        let fingerprint =
            LogFileFingerprint::from_metadata(&fs::metadata(&source).unwrap()).unwrap();
        storage
            .save_log_events(
                "omp",
                &source,
                fingerprint.size,
                fingerprint.modified_nanos,
                &json!({"schema_version":9,"events":old}).to_string(),
            )
            .unwrap();
        if !source_present {
            fs::remove_file(&source).unwrap();
        }
        let complete = source_present && !invalid_tier;
        let mut snapshots = Vec::new();
        for credits in [false, true] {
            let mut pricing = crate::pricing::test_bundled_pricing();
            pricing.codex_credit_mode = credits;
            let (outcome, histories) =
                source_scan_at(&storage, directory.path(), "account-a", &pricing, now);
            assert_eq!(outcome.events.len(), 2);
            let mut costs: Vec<_> = outcome.events.iter().map(|event| event.cost).collect();
            costs.sort_by(|left, right| left.partial_cmp(right).unwrap());
            if complete {
                let expected = [0.000068, 0.0000926];
                for (cost, expected) in costs.into_iter().zip(expected) {
                    assert!((cost.unwrap() - expected).abs() < 1e-12);
                }
            } else {
                assert_eq!(costs, vec![None, None]);
            }
            for history in &histories {
                let period = history.today.as_ref().unwrap();
                assert_eq!(period.tokens, 1066);
                assert_eq!(period.estimate_complete, complete);
                assert!(period.unknown_models.is_empty());
                if complete {
                    assert!((period.estimated_cost_usd.unwrap() - 0.0001606).abs() < 1e-12);
                } else {
                    assert_eq!(period.estimated_cost_usd, None);
                }
            }
            snapshots.push(serde_json::to_value(&histories).unwrap());
            assert!(
                !source_scan_at(&storage, directory.path(), "account-b", &pricing, now)
                    .0
                    .included,
                "reparse must not transfer retained requests to another account"
            );
        }
        let retained: Vec<SessionUsageEvent> =
            storage.load_usage_events("omp", "account-a", 1).unwrap();
        assert_eq!(retained.len(), 2);
        let mut retained_keys: Vec<_> = retained
            .iter()
            .map(|event| entry_key(&serde_json::to_value(event).unwrap()).unwrap())
            .collect();
        retained_keys.sort();
        assert_eq!(retained_keys, original_keys);
        for event in &retained {
            assert_eq!(event.speed, complete.then_some(RequestSpeed::Standard));
            assert_eq!(event.speed_evidence.is_some(), complete);
            assert_eq!(event.purpose.as_deref(), Some("title"));
            assert_eq!(event.total, event.input + event.output);
        }
        if source_present {
            fs::remove_file(&source).unwrap();
        }
        drop(storage);
        let reopened = Storage::open(&database).unwrap();
        for (index, credits) in [false, true].into_iter().enumerate() {
            let mut pricing = crate::pricing::test_bundled_pricing();
            pricing.codex_credit_mode = credits;
            let (outcome, histories) =
                source_scan_at(&reopened, directory.path(), "account-a", &pricing, now);
            assert_eq!(outcome.events.len(), 2);
            assert_eq!(serde_json::to_value(&histories).unwrap(), snapshots[index]);
            assert!(
                !source_scan_at(&reopened, directory.path(), "account-b", &pricing, now)
                    .0
                    .included
            );
        }
    }
}

#[test]
fn codex_62_schema_ten_refresh_reprices_auxiliary_calls_and_retains_tiers() {
    let astra = json!({"type":"model_usage","id":"title","purpose":"title",
        "timestamp":"2026-07-12T14:01:00Z","provider":"openai-codex","model":"gpt-6.2-astra",
        "usage":{"input":1000,"output":50,"cacheRead":25000,"cacheWrite":0,"totalTokens":26050,
            "premiumRequests":0,"cost":{"input":0.008,"output":0.002,
                "cacheRead":0.01,"cacheWrite":0,"total":0.02}}});
    let sol = json!({"type":"model_usage","id":"probe","purpose":"task-completion-probe",
        "timestamp":"2026-07-12T14:02:00Z","provider":"openai-codex","model":"gpt-6.2-sol",
        "usage":{"input":2000,"output":60,"cacheRead":60000,"cacheWrite":0,"totalTokens":62060,
            "premiumRequests":0,"cost":{"input":0.004,"output":0.0006,
                "cacheRead":0.006,"cacheWrite":0,"total":0.0106}}});
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 14, 4, 0).unwrap();
    for source_present in [true, false] {
        let directory = tempdir().unwrap();
        let home = directory.path();
        let database = home.join("cache.db");
        let storage = Storage::open(&database).unwrap();
        write_session(
            home,
            "codex-62.jsonl",
            &[astra.clone(), sol.clone(), astra.clone()],
        );
        let source = fs::canonicalize(home.join("agent/sessions/codex-62.jsonl")).unwrap();
        let mut old =
            serde_json::to_value(parse_jsonl(&fs::read_to_string(&source).unwrap())).unwrap();
        let old_events = old.as_array_mut().unwrap();
        for event in old_events.iter_mut() {
            event["speed"] = Value::Null;
            event["speed_evidence"] = Value::Null;
        }
        let expected_keys = [
            entry_key(&old_events[0]).unwrap(),
            entry_key(&old_events[1]).unwrap(),
        ];
        storage
            .record_usage_events("omp", "account-a", 1, old_events, entry_key)
            .unwrap();
        let fingerprint =
            LogFileFingerprint::from_metadata(&fs::metadata(&source).unwrap()).unwrap();
        storage
            .save_log_events(
                "omp",
                &source,
                fingerprint.size,
                fingerprint.modified_nanos,
                &json!({"schema_version":10,"events":old}).to_string(),
            )
            .unwrap();
        if !source_present {
            fs::remove_file(&source).unwrap();
        }

        let assert_refresh = |storage: &Storage| {
            for credits in [false, true] {
                let mut pricing = crate::pricing::test_bundled_pricing();
                pricing.codex_credit_mode = credits;
                let (outcome, histories) =
                    source_scan_at(storage, home, "account-a", &pricing, now);
                assert_eq!(outcome.events.len(), 2);
                for (event, (model, cost)) in outcome
                    .events
                    .iter()
                    .zip([("gpt-6.2-astra", 0.02), ("gpt-6.2-sol", 0.0106)])
                {
                    assert_eq!(event.model, model);
                    if source_present {
                        assert!((event.cost.unwrap() - cost).abs() < 1e-12);
                    } else {
                        // Schema 10 cannot distinguish a missing tier from invalid explicit
                        // metadata, so a missing source cannot safely be upgraded.
                        assert_eq!(event.cost, None);
                    }
                }
                for history in histories {
                    for period in [history.today.unwrap(), history.last_30_days.unwrap()] {
                        assert_eq!(period.tokens, 88_110);
                        assert_eq!(period.estimate_complete, source_present);
                        assert!(period.unknown_models.is_empty());
                        if source_present {
                            assert!((period.estimated_cost_usd.unwrap() - 0.0306).abs() < 1e-12);
                        } else {
                            assert_eq!(period.estimated_cost_usd, None);
                        }
                    }
                }
                assert!(
                    !source_scan_at(storage, home, "account-b", &pricing, now)
                        .0
                        .included
                );
            }
            let retained: Vec<SessionUsageEvent> =
                storage.load_usage_events("omp", "account-a", 1).unwrap();
            assert_eq!(retained.len(), 2);
            for event in retained {
                let key = entry_key(&serde_json::to_value(&event).unwrap()).unwrap();
                assert!(expected_keys.contains(&key));
                assert_eq!(
                    event.speed,
                    source_present.then_some(RequestSpeed::Standard)
                );
                assert_eq!(event.speed_evidence.is_some(), source_present);
            }
        };
        assert_refresh(&storage);
        if source_present {
            fs::remove_file(&source).unwrap();
        }
        drop(storage);
        assert_refresh(&Storage::open(&database).unwrap());
    }
}

#[test]
fn codex_63_schema_fourteen_reprices_only_jobs_with_source_evidence() {
    let now = Utc.with_ymd_and_hms(2026, 12, 12, 3, 40, 0).unwrap();
    let account = "account-a";
    for (source_present, counter, unproven_speed) in [
        (true, 0, false),
        (false, 0, false),
        (true, 1, false),
        (true, 1, true),
        (false, 0, true),
    ] {
        let directory = tempdir().unwrap();
        let home = directory.path();
        let database = home.join("cache.db");
        let storage = Storage::open(&database).unwrap();
        let job = json!({"type":"model_usage","id":"job","purpose":"job-widget",
            "timestamp":"2026-12-12T03:35:00Z","provider":"openai-codex","model":"gpt-6.3-astra",
            "api":"openai-codex-responses","stopReason":"toolUse",
            "usage":{"input":300000,"output":1000,"cacheRead":10000,"cacheWrite":0,
                "totalTokens":311000,"premiumRequests":counter,
                "cost":{"input":0.3,"output":0.1,"cacheRead":0.01,"cacheWrite":0,"total":0.41}}});
        write_session(home, "job.jsonl", &[job]);
        let source = fs::canonicalize(home.join("agent/sessions/job.jsonl")).unwrap();
        let mut old =
            serde_json::to_value(parse_jsonl(&fs::read_to_string(&source).unwrap())).unwrap();
        old[0]["speed"] = json!(unproven_speed.then_some("standard"));
        old[0]["speed_evidence"] = Value::Null;
        let key = entry_key(&old[0]).unwrap();
        storage
            .record_usage_events("omp", account, 1, old.as_array().unwrap(), entry_key)
            .unwrap();
        let fingerprint =
            LogFileFingerprint::from_metadata(&fs::metadata(&source).unwrap()).unwrap();
        storage
            .save_log_events(
                "omp",
                &source,
                fingerprint.size,
                fingerprint.modified_nanos,
                &json!({"schema_version":14,
                    "identity_hash":crate::hashing::sha256_hex(account.as_bytes()),
                    "events":old})
                .to_string(),
            )
            .unwrap();
        if !source_present {
            fs::remove_file(&source).unwrap();
        }

        let priced = source_present && counter == 0;
        let assert_refresh = |storage: &Storage| {
            // The catalog is not the estimate. Only the API basis adds long-context pricing.
            for (credits, expected) in [(false, 4.868), (true, 2.444)] {
                let mut pricing = crate::pricing::test_bundled_pricing();
                pricing.codex_credit_mode = credits;
                let (outcome, histories) = source_scan_at(storage, home, account, &pricing, now);
                let assert_cost = |cost: Option<f64>| {
                    if priced {
                        assert!((cost.unwrap() - expected).abs() < 1e-12);
                    } else {
                        assert_eq!(cost, None);
                    }
                };
                assert_eq!(outcome.events.len(), 1);
                assert_cost(outcome.events[0].cost);
                for history in histories {
                    let period = history.last_30_days.unwrap();
                    assert_eq!(period.tokens, 311_000);
                    assert_eq!(period.estimate_complete, priced);
                    assert!(period.unknown_models.is_empty());
                    assert_cost(period.estimated_cost_usd);
                }
            }
            let facts: Vec<Value> = storage.load_usage_events("omp", account, 1).unwrap();
            assert_eq!(facts.len(), 1);
            assert_eq!(entry_key(&facts[0]).unwrap(), key);
            assert_eq!(
                facts[0]["speed_evidence"],
                json!(priced.then_some("codex63_premium_requests"))
            );
        };
        assert_refresh(&storage);
        if source_present {
            fs::remove_file(&source).unwrap();
        }
        drop(storage);
        assert_refresh(&Storage::open(&database).unwrap());
    }
}

#[test]
fn astra_priority_branch_reprices_independent_jobs_after_receipt_upgrade() {
    use crate::providers::log_usage::{guarded_file_stamp, JournalSummary};
    use crate::providers::omp_usage::session::stamp_sources;

    let dir = tempdir().unwrap();
    let home = dir.path();
    let db = home.join("local.db");
    let storage = Storage::open(&db).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 12, 20, 4, 0, 0).unwrap();
    let branch =
        json!({"type":"service_tier_change","id":"tier","serviceTier":{"openai":"priority"}});
    let recap = json!({"type":"model_usage","id":"recap","purpose":"recap","parentId":"tier",
        "timestamp":"2026-12-20T03:35:00Z","provider":"openai-codex","model":"gpt-6.3-astra",
        "runtime":{"version":"19.8.2"},"api":"openai-codex-responses","stopReason":"stop",
        "usage":{"input":300000,"output":1000,"cacheRead":10000,"cacheWrite":0,
            "totalTokens":311000,"premiumRequests":1,
            "cost":{"input":4.8,"output":0.08,"cacheRead":0.008,"cacheWrite":0,"total":4.888}}});
    let caption = json!({"type":"model_usage","id":"caption","purpose":"job-caption",
        "parentId":"recap","timestamp":"2026-12-20T03:36:00Z",
        "provider":"openai-codex","model":"gpt-6.3-astra",
        "runtime":{"version":"19.8.4"},"api":"openai-codex-responses","stopReason":"stop",
        "usage":{"input":400,"output":20,"cacheRead":0,"cacheWrite":0,
            "totalTokens":420,"premiumRequests":0,
            "cost":{"input":0.0032,"output":0.0008,"cacheRead":0,"cacheWrite":0,"total":0.004}}});
    write_session(home, "jobs.jsonl", &[branch, recap, caption]);
    let source = fs::canonicalize(home.join("agent/sessions/jobs.jsonl")).unwrap();
    let mut events = parse_jsonl(&fs::read_to_string(&source).unwrap());
    stamp_sources(&source, &mut events);
    let mut old = serde_json::to_value(events).unwrap();
    for job in old.as_array_mut().unwrap() {
        job["speed"] = Value::Null;
        job["speed_evidence"] = Value::Null;
        job["inference_blocked"] = json!(true);
    }
    storage
        .record_usage_events("omp", "a", 1, old.as_array().unwrap(), entry_key)
        .unwrap();
    let file = fs::File::open(&source).unwrap();
    let fp = LogFileFingerprint::from_metadata(&file.metadata().unwrap()).unwrap();
    let owner = crate::hashing::sha256_hex(b"a");
    storage
        .publish_omp_log(
            &source,
            &owner,
            28,
            (fp.size, fp.modified_nanos),
            &guarded_file_stamp(&file, fp).unwrap(),
            &json!({"schema_version":28,"identity_hash":owner,"events":old}).to_string(),
            &serde_json::to_string(&JournalSummary::default()).unwrap(),
        )
        .unwrap();
    drop(file);
    let check = |storage: &Storage| {
        for (credits, fast) in [(false, 9.736), (true, 4.888)] {
            let mut pricing = crate::pricing::test_bundled_pricing();
            pricing.codex_credit_mode = credits;
            let (outcome, histories) = source_scan_at(storage, home, "a", &pricing, now);
            assert_eq!(outcome.events.len(), 2);
            assert!((outcome.events[0].cost.unwrap() - fast).abs() < 1e-12);
            assert!((outcome.events[1].cost.unwrap() - 0.004).abs() < 1e-12);
            for history in histories {
                let period = history.last_30_days.unwrap();
                assert!(period.estimate_complete);
                assert_eq!(period.tokens, 311_420);
                assert!((period.estimated_cost_usd.unwrap() - fast - 0.004).abs() < 1e-12);
            }
        }
    };
    check(&storage);
    drop(storage);
    fs::remove_file(source).unwrap();
    check(&Storage::open(&db).unwrap());
}
