use serde_json::{json, Value};

use super::{
    normalize_anonymous_occurrences, parse_jsonl, RequestSpeed, SessionUsageEvent, SpeedEvidence,
};

fn auxiliary(input: u64, output: u64, multiplier: f64) -> Value {
    json!({
        "type": "model_usage", "parentId": "fast", "timestamp": "2026-09-08T01:02:03Z",
        "purpose": "memory", "provider": "openai-codex", "model": "gpt-6.1-sol",
        "usage": {"input": input, "output": output, "cacheRead": 0, "cacheWrite": 0,
            "cost": {"input": input as f64 * 2.0 * multiplier / 1_000_000.0,
                "output": output as f64 * 10.0 * multiplier / 1_000_000.0,
                "total": (input as f64 * 2.0 + output as f64 * 10.0) * multiplier / 1_000_000.0}}
    })
}

fn journal(entries: &[Value]) -> String {
    [
        json!({"type": "session", "id": "session"}),
        json!({"type": "service_tier_change", "id": "fast", "serviceTier": {"openai": "priority"}}),
    ]
    .into_iter()
    .chain(entries.iter().cloned())
    .map(|value| value.to_string())
    .collect::<Vec<_>>()
    .join("\n")
}

#[test]
fn real_memory_cost_evidence_recovers_standard_despite_priority_branch() {
    let first = auxiliary(279, 145, 1.0);
    let mut second = auxiliary(270, 120, 1.0);
    second["usage"]["reasoningTokens"] = json!(50);
    let events = parse_jsonl(&journal(&[first, second]));
    for event in &events {
        assert_eq!(event.speed, Some(RequestSpeed::Standard));
        assert_eq!(event.speed_evidence, Some(SpeedEvidence::Omp1811Cost));
        assert_eq!(event.entry_kind.as_deref(), Some("model_usage"));
        assert_eq!(event.purpose.as_deref(), Some("memory"));
    }
    assert_eq!(
        (events[0].input, events[0].output, events[0].total),
        (279, 145, 424)
    );
    assert_eq!(
        (events[1].input, events[1].output, events[1].total),
        (270, 120, 390)
    );
    let encoded = serde_json::to_string(&events).unwrap();
    let retained: Vec<SessionUsageEvent> = serde_json::from_str(&encoded).unwrap();
    assert_eq!(retained[0].speed, Some(RequestSpeed::Standard));
    assert!(retained[0].recorded_cost.is_some());
}

#[test]
fn cache_warm_preserves_verified_fast_and_ultrafast_producer_multipliers() {
    for (multiplier, expected) in [(2.5, RequestSpeed::Fast), (8.0, RequestSpeed::Ultrafast)] {
        let mut call = auxiliary(279, 145, multiplier);
        call["purpose"] = json!("cache-warm");
        assert_eq!(parse_jsonl(&journal(&[call]))[0].speed, Some(expected));
    }
}

#[test]
fn missing_conflicting_and_zero_cost_evidence_stays_unknown() {
    let mut absent = auxiliary(279, 145, 1.0);
    absent["usage"].as_object_mut().unwrap().remove("cost");
    let mut missing_bucket = auxiliary(279, 145, 1.0);
    missing_bucket["usage"]["cost"]
        .as_object_mut()
        .unwrap()
        .remove("output");
    let mut conflicting = auxiliary(279, 145, 1.0);
    conflicting["usage"]["cost"]["total"] = json!(0.004016);
    let zero = auxiliary(0, 0, 1.0);
    let mut unsupported = auxiliary(279, 145, 1.0);
    unsupported["model"] = json!("unproven-model");
    let mut negative = auxiliary(279, 145, 1.0);
    negative["usage"]["cost"]["cacheRead"] = json!(-1.0);
    for event in parse_jsonl(&journal(&[
        absent,
        missing_bucket,
        conflicting,
        zero,
        unsupported,
        negative,
    ])) {
        assert_eq!(event.speed, None);
        assert_eq!(event.speed_evidence, None);
    }
}

#[test]
fn explicit_request_tier_wins_but_invalid_or_conflicting_explicit_tiers_do_not_fall_back() {
    let mut explicit = auxiliary(279, 145, 1.0);
    explicit["serviceTier"] = json!("ultrafast");
    let mut conflict = explicit.clone();
    conflict["service_tier"] = json!("default");
    let mut invalid = explicit.clone();
    invalid["serviceTier"] = json!("unknown-tier");
    let mut assistant = json!({"type":"message", "parentId":"fast", "timestamp":"2026-09-08T01:02:03Z",
        "message":{"role":"assistant", "provider":"openai-codex", "model":"gpt-6.1-sol",
            "serviceTier":"unknown-tier", "usage":{"input":279,"output":145}}});
    let mut events = parse_jsonl(&journal(&[explicit, conflict, invalid, assistant.clone()]));
    assert_eq!(events.remove(0).speed, Some(RequestSpeed::Ultrafast));
    assert!(events.iter().all(|event| event.speed.is_none()));
    assistant["message"]["serviceTier"] = json!("default");
    assert_eq!(
        parse_jsonl(&journal(&[assistant]))[0].speed,
        Some(RequestSpeed::Standard)
    );
}

#[test]
fn legacy_boolean_is_unknown_and_identity_and_anonymous_occurrences_survive() {
    let mut events = parse_jsonl(&journal(&[
        auxiliary(279, 145, 1.0),
        auxiliary(279, 145, 1.0),
    ]));
    normalize_anonymous_occurrences(&mut events);
    let mut legacy = serde_json::to_value(&events).unwrap();
    for (index, event) in legacy.as_array_mut().unwrap().iter_mut().enumerate() {
        let event = event.as_object_mut().unwrap();
        event.remove("speed");
        event.remove("speed_evidence");
        event.remove("recorded_cost");
        event.remove("entry_kind");
        event.remove("purpose");
        event.insert("is_fast".into(), json!(index == 0));
    }
    let retained: Vec<SessionUsageEvent> = serde_json::from_value(legacy).unwrap();
    assert_eq!(retained.len(), 2);
    for (index, event) in retained.iter().enumerate() {
        assert_eq!(event.speed, None);
        assert_eq!(event.total, 424);
        assert_eq!(event.session_id.as_deref(), Some("session"));
        assert_eq!(event.anonymous_occurrence, index as u64 + 1);
    }
}

#[test]
fn cache_warm_requires_consistent_disjoint_bucket_costs() {
    let mut warm = auxiliary(100, 20, 2.5);
    warm["purpose"] = json!("cache-warm");
    warm["usage"]["cacheRead"] = json!(50);
    warm["usage"]["cost"]["cacheRead"] = json!(0.0000125);
    warm["usage"]["cost"]["total"] = json!(0.0010125);
    let mut conflict = warm.clone();
    conflict["usage"]["cost"]["input"] = json!(0.00025);
    conflict["usage"]["cost"]["output"] = json!(0.00075);
    let events = parse_jsonl(&journal(&[warm, conflict]));
    assert_eq!(events[0].speed, Some(RequestSpeed::Fast));
    assert_eq!(events[0].total, 170);
    // Same total but conflicting per-bucket evidence is not a valid speed match.
    assert_eq!(events[1].speed, None);
}

#[test]
fn producer_evidence_does_not_accept_display_api_multipliers() {
    for multiplier in [2.0, 6.0] {
        let events = parse_jsonl(&journal(&[auxiliary(279, 145, multiplier)]));
        assert_eq!(events[0].speed, None);
    }
}

fn terra_probe(multiplier: f64) -> Value {
    json!({"type":"model_usage","id":"b568ea05","parentId":"fast",
        "timestamp":"2026-10-28T07:28:38.096Z","purpose":"task-completion-probe",
        "provider":"openai-codex","model":"gpt-6.1-terra",
        "usage":{"input":549,"output":31,"cacheRead":60544,"cacheWrite":0,
            "totalTokens":61124,
            "cost":{"input":0.000549 * multiplier,"output":0.000155 * multiplier,
                "cacheRead":0.0030272 * multiplier,"cacheWrite":0,
                "total":0.0037312 * multiplier}}})
}

#[test]
fn terra_18132_cache_heavy_probe_recovers_only_verified_standard_and_fast() {
    for (multiplier, expected) in [(1.0, RequestSpeed::Standard), (2.5, RequestSpeed::Fast)] {
        let event = parse_jsonl(&journal(&[terra_probe(multiplier)])).remove(0);
        assert_eq!(event.speed, Some(expected));
        assert_eq!(event.speed_evidence, Some(SpeedEvidence::Omp18132TerraCost));
        assert_eq!(event.total, 61124);
        assert_eq!(
            (event.input, event.output, event.cache_read),
            (549, 31, 60544)
        );
        let retained: SessionUsageEvent =
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
        assert_eq!(retained.speed, Some(expected));
        assert_eq!(retained.speed_evidence, event.speed_evidence);
    }
    // Producer has no API long-context surcharge.
    let mut long = terra_probe(1.0);
    long["usage"]["input"] = json!(272001);
    long["usage"]["totalTokens"] = json!(332576);
    long["usage"]["cost"]["input"] = json!(0.272001);
    long["usage"]["cost"]["total"] = json!(0.2751832);
    assert_eq!(
        parse_jsonl(&journal(&[long]))[0].speed,
        Some(RequestSpeed::Standard)
    );
}

#[test]
fn terra_inference_rejects_unproven_tiers_aliases_and_inconsistent_evidence() {
    let mut cases: Vec<Value> = [0.0, 0.5, 2.0, 6.0, 8.0]
        .into_iter()
        .map(terra_probe)
        .collect();
    let mut wrong_total = terra_probe(1.0);
    wrong_total["usage"]["cost"]["total"] = json!(0.004);
    cases.push(wrong_total);
    let mut wrong_buckets = terra_probe(1.0);
    wrong_buckets["usage"]["cost"]["input"] = json!(0.000649);
    wrong_buckets["usage"]["cost"]["output"] = json!(0.000055);
    cases.push(wrong_buckets);
    let mut missing_bucket = terra_probe(1.0);
    missing_bucket["usage"]["cost"]
        .as_object_mut()
        .unwrap()
        .remove("cacheRead");
    cases.push(missing_bucket);
    let mut invalid_cost = terra_probe(1.0);
    invalid_cost["usage"]["cost"]["input"] = json!(-0.000549);
    cases.push(invalid_cost);
    for tier in [Value::Null, json!("flex"), json!("not-a-tier")] {
        let mut invalid = terra_probe(1.0);
        invalid["serviceTier"] = tier;
        cases.push(invalid);
    }
    let mut conflict = terra_probe(1.0);
    conflict["serviceTier"] = json!("default");
    conflict["service_tier"] = json!("priority");
    cases.push(conflict);
    for model in [
        "openai/gpt-6.1-terra",
        "gpt-6.1-terra-high",
        "unproven-model",
    ] {
        let mut alias = terra_probe(1.0);
        alias["model"] = json!(model);
        cases.push(alias);
    }
    for call in cases {
        let event = parse_jsonl(&journal(std::slice::from_ref(&call))).remove(0);
        assert_eq!(event.speed, None, "{call}");
        assert_eq!(event.speed_evidence, None);
    }
    // A fork's reset-to-zero costs are not proof of a free Standard request.
    let inherited = [
        json!({"type":"session","id":"fork","parentSession":"original",
            "timestamp":"2026-10-28T08:00:00Z"}),
        terra_probe(0.0),
    ]
    .map(|entry| entry.to_string())
    .join("\n");
    let event = parse_jsonl(&inherited).remove(0);
    assert_eq!(event.inherited_from_fork, Some(true));
    assert_eq!(event.speed, None);
    assert_eq!(event.total, 61124);
}

#[test]
fn orchestration_buckets_are_merged_before_speed_inference_without_readding_total() {
    for reported_total in [None, Some(10)] {
        let mut call = auxiliary(2, 2, 2.5);
        call["usage"]["orchestration"] = json!({"input":3,"output":3});
        if let Some(total) = reported_total {
            call["usage"]["totalTokens"] = json!(total);
        }
        let event = parse_jsonl(&journal(&[call])).remove(0);
        assert_eq!(
            (event.input, event.output, event.cache_read, event.total),
            (5, 5, 0, 10)
        );
        assert_eq!(event.speed, Some(RequestSpeed::Standard));
        assert!(event.has_complete_usage());
        let retained: SessionUsageEvent =
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
        assert_eq!(
            (retained.input, retained.output, retained.total),
            (5, 5, 10)
        );
        let source = retained.orchestration.unwrap();
        assert_eq!((source.input, source.output, source.cache_read), (3, 3, 0));
    }
    let mut cached = auxiliary(2, 2, 2.5);
    cached["usage"]["orchestration"] = json!({"input":3,"output":3,"cacheRead":2});
    cached["usage"]["cost"]["cacheRead"] = json!(0.0000002);
    cached["usage"]["cost"]["total"] = json!(0.0000602);
    let event = parse_jsonl(&journal(&[cached])).remove(0);
    assert_eq!(
        (event.input, event.output, event.cache_read, event.total),
        (5, 5, 2, 12)
    );
    assert_eq!(event.speed, Some(RequestSpeed::Standard));
}

#[test]
fn malformed_or_unsupported_orchestration_cannot_be_mistaken_for_speed() {
    for invalid in [
        Value::Null,
        json!([]),
        json!({"input":-1}),
        json!({"input":"3"}),
        json!({"input":3.5}),
        json!({"cacheWrite":3}),
        json!({"input":u64::MAX}),
    ] {
        let mut call = auxiliary(2, 2, 2.5);
        call["usage"]["orchestration"] = invalid;
        let event = parse_jsonl(&journal(&[call.clone()])).remove(0);
        assert_eq!(event.speed, None);
        assert!(!event.has_complete_usage());
        call["serviceTier"] = json!("priority");
        let explicit = parse_jsonl(&journal(&[call])).remove(0);
        assert_eq!(explicit.speed, Some(RequestSpeed::Fast));
        assert!(!explicit.has_complete_usage());
    }
}

#[test]
fn producer_free_cache_writes_and_long_context_do_not_use_api_rates() {
    let mut writes = auxiliary(1, 1, 1.0);
    writes["usage"]["cacheWrite"] = json!(7);
    writes["usage"]["cost"]["cacheWrite"] = json!(0.0);
    let event = parse_jsonl(&journal(&[writes])).remove(0);
    assert_eq!((event.cache_write, event.total), (7, 9));
    assert_eq!(event.speed, Some(RequestSpeed::Standard));
    for (model, factor) in [("gpt-6.1-sol", 1.0), ("gpt-6-astra", 5.0)] {
        let mut long = auxiliary(272_001, 1, factor);
        long["model"] = json!(model);
        let event = parse_jsonl(&journal(&[long])).remove(0);
        assert_eq!(event.speed, Some(RequestSpeed::Standard));
        assert_eq!(event.input, 272_001);
    }
}

fn luna_title(second: bool) -> Value {
    let (input, output, input_cost, output_cost, total_cost) = if second {
        (420, 52, 0.000042, 0.000026, 0.000068)
    } else {
        (511, 83, 0.0000511, 0.0000415, 0.0000926)
    };
    json!({"type":"model_usage","parentId":"fast","purpose":"title",
        "timestamp":"2026-11-10T07:28:38.096Z","provider":"openai-codex","model":"gpt-6-luna",
        "usage":{"input":input,"output":output,"cacheRead":0,"cacheWrite":0,
            "reasoningTokens":50,"totalTokens":input + output,
            "cost":{"input":input_cost,"output":output_cost,"cacheRead":0,"cacheWrite":0,
                "total":total_cost}}})
}

#[test]
fn luna_18186_real_titles_recover_standard_without_inheriting_priority_or_reasoning() {
    for (second, expected) in [(false, (511, 83, 594)), (true, (420, 52, 472))] {
        let event = parse_jsonl(&journal(&[luna_title(second)])).remove(0);
        assert_eq!(event.speed, Some(RequestSpeed::Standard));
        assert_eq!(event.speed_evidence, Some(SpeedEvidence::Omp18186LunaCost));
        assert_eq!((event.input, event.output, event.total), expected);
        assert_eq!(event.purpose.as_deref(), Some("title"));
        assert!(event.has_complete_usage());
        let retained: SessionUsageEvent =
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();
        assert_eq!(retained.speed, event.speed);
        assert_eq!(retained.speed_evidence, event.speed_evidence);
    }
    let mut cached = luna_title(false);
    cached["usage"]["cacheRead"] = json!(100);
    cached["usage"]["cacheWrite"] = json!(7);
    cached["usage"]["totalTokens"] = json!(701);
    cached["usage"]["cost"]["cacheRead"] = json!(0.000001);
    cached["usage"]["cost"]["total"] = json!(0.0000936);
    let event = parse_jsonl(&journal(&[cached])).remove(0);
    assert_eq!(event.speed, Some(RequestSpeed::Standard));
    assert_eq!(
        (event.cache_read, event.cache_write, event.total),
        (100, 7, 701)
    );
}

#[test]
fn luna_inference_rejects_unverified_multipliers_aliases_and_bad_cost_or_tier_evidence() {
    let mut cases = Vec::new();
    for multiplier in [0.0, 0.5, 2.0, 2.5, 6.0, 8.0] {
        let mut call = luna_title(false);
        for bucket in ["input", "output", "cacheRead", "cacheWrite", "total"] {
            let cost = call["usage"]["cost"][bucket].as_f64().unwrap();
            call["usage"]["cost"][bucket] = json!(cost * multiplier);
        }
        cases.push(call);
    }
    let mut wrong_buckets = luna_title(false);
    wrong_buckets["usage"]["cost"]["input"] = json!(0.0000415);
    wrong_buckets["usage"]["cost"]["output"] = json!(0.0000511);
    cases.push(wrong_buckets);
    let mut wrong_total = luna_title(false);
    wrong_total["usage"]["cost"]["total"] = json!(0.0001);
    cases.push(wrong_total);
    let mut missing_bucket = luna_title(false);
    missing_bucket["usage"]["cost"]
        .as_object_mut()
        .unwrap()
        .remove("output");
    cases.push(missing_bucket);
    let mut absent = luna_title(false);
    absent["usage"].as_object_mut().unwrap().remove("cost");
    cases.push(absent);
    let mut negative = luna_title(false);
    negative["usage"]["cost"]["cacheRead"] = json!(-1);
    cases.push(negative);
    for tier in [Value::Null, json!("flex"), json!("invalid-tier")] {
        let mut call = luna_title(false);
        call["serviceTier"] = tier;
        cases.push(call);
    }
    let mut conflict = luna_title(false);
    conflict["serviceTier"] = json!("default");
    conflict["service_tier"] = json!("priority");
    cases.push(conflict);
    for model in [
        "openai/gpt-6-luna",
        "openai-codex/gpt-6-luna",
        "gpt-6-luna-high",
        "gpt-6-luna-fast",
    ] {
        let mut call = luna_title(false);
        call["model"] = json!(model);
        cases.push(call);
    }
    for call in cases {
        let event = parse_jsonl(&journal(std::slice::from_ref(&call))).remove(0);
        assert_eq!(event.speed, None, "{call}");
        assert_eq!(event.speed_evidence, None);
        assert_eq!((event.input, event.output, event.total), (511, 83, 594));
    }
    let mut inherited = luna_title(false);
    inherited["usage"]["cost"] =
        json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0});
    let content = [
        json!({"type":"session","id":"fork","parentSession":"original",
            "timestamp":"2026-11-10T08:00:00Z"}),
        inherited,
    ]
    .map(|entry| entry.to_string())
    .join("\n");
    let event = parse_jsonl(&content).remove(0);
    assert_eq!(event.inherited_from_fork, Some(true));
    assert_eq!(event.speed, None);
    assert_eq!(event.total, 594);
}

fn codex_63_job() -> Value {
    json!({
        "type":"model_usage", "purpose":"job-caption", "timestamp":"2026-12-11T20:00:00Z",
        "runtime":{"version":"19.4.11"}, "api":"openai-codex-responses", "stopReason":"stop",
        "provider":"openai-codex","model":"gpt-6.3-astra",
        "usage":{"input":1000,"output":50,"cacheRead":3000,"cacheWrite":0,"totalTokens":4050,
            "premiumRequests":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}}
    })
}

#[test]
fn codex_63_premium_counter_applies_across_jobs_and_normal_completions() {
    for (version, purpose, reason) in [
        ("19.4.11", "recap", "stop"),
        ("19.4.11", "title-fork", "stop"),
        ("19.5.1", "title-fork", "stop"),
        ("19.5.1", "job-caption", "stop"),
        ("19.5.1", "job-widget", "toolUse"),
        ("18.22.2", "unknown", "length"),
    ] {
        let mut original = codex_63_job();
        original["runtime"]["version"] = json!(version);
        original["purpose"] = json!(purpose);
        original["stopReason"] = json!(reason);
        let event = parse_jsonl(&journal(&[original])).remove(0);
        assert_eq!(event.speed, Some(RequestSpeed::Standard));
        assert_eq!(
            event.speed_evidence,
            Some(SpeedEvidence::Codex63PremiumRequests)
        );
        let retained: SessionUsageEvent =
            serde_json::from_value(serde_json::to_value(event).unwrap()).unwrap();
        assert_eq!(retained.speed, Some(RequestSpeed::Standard));
    }
    let mut anonymous = codex_63_job();
    anonymous.as_object_mut().unwrap().remove("runtime");
    anonymous.as_object_mut().unwrap().remove("purpose");
    assert_eq!(
        parse_jsonl(&journal(&[anonymous]))[0].speed,
        Some(RequestSpeed::Standard)
    );
}

#[test]
fn codex_63_jobs_reject_untrusted_or_contradictory_evidence() {
    let call = codex_63_job();
    let parse = |entry| parse_jsonl(&journal(&[entry])).remove(0);
    for (field, value) in [
        ("/usage/premiumRequests", json!(1)),
        ("/usage/premiumRequests", Value::Null),
        ("/usage/premiumRequests", json!("0")),
        ("/usage/cost/input", json!(0.01)),
        ("/usage/cost/output", json!(-1)),
        ("/usage/cost/total", json!(0.01)),
        ("/usage/cost/cacheRead", Value::Null),
        ("/usage/totalTokens", json!(4049)),
        ("/usage/output", Value::Null),
        ("/usage/cacheWrite", json!("0")),
        ("/model", json!("gpt-6.3-astra-fast")),
        ("/api", json!("openai-responses")),
        ("/stopReason", json!("error")),
        ("/stopReason", json!("aborted")),
        ("/stopReason", json!("unknown")),
    ] {
        let mut bad = call.clone();
        *bad.pointer_mut(field).unwrap() = value;
        assert_eq!(parse(bad).speed, None, "{field}");
    }
    for key in ["premiumRequests", "totalTokens", "cacheWrite", "cost"] {
        let mut bad = call.clone();
        bad["usage"].as_object_mut().unwrap().remove(key);
        assert_eq!(parse(bad).speed, None, "{key}");
    }
    let mut bad_cost = call.clone();
    bad_cost["usage"]["cost"]["cacheWrite"] = json!(0.01);
    bad_cost["usage"]["cost"]["total"] = json!(0.01);
    assert_eq!(parse(bad_cost).speed, None);
    let mut empty = call.clone();
    for bucket in ["input", "output", "cacheRead", "totalTokens"] {
        empty["usage"][bucket] = json!(0);
    }
    assert_eq!(parse(empty).speed, None);
    let mut wrong_provider = call.clone();
    wrong_provider["provider"] = json!("openai");
    assert!(parse_jsonl(&journal(&[wrong_provider])).is_empty());
    let mut assistant = call.clone();
    assistant["role"] = json!("assistant");
    assert_eq!(
        parse(json!({"type":"message","message":assistant})).speed,
        None
    );
    let mut explicit = call.clone();
    explicit["serviceTier"] = json!("priority");
    assert_eq!(parse(explicit.clone()).speed, Some(RequestSpeed::Fast));
    explicit["service_tier"] = json!("default");
    assert_eq!(parse(explicit).speed, None);
    let mut flex = call.clone();
    flex["serviceTier"] = json!("flex");
    assert_eq!(parse(flex).speed, None);
    for header in [
        json!({"type":"session","parentSession":"source","timestamp":"2026-12-12T00:00:00Z"}),
        json!({"type":"session","parentSession":"source"}),
    ] {
        assert_eq!(parse_jsonl(&format!("{header}\n{call}"))[0].speed, None);
    }
}

#[test]
fn codex_63_counter_cannot_override_a_nonstandard_or_invalid_branch() {
    for tier in ["default", "priority", "ultrafast", "flex"] {
        let branch = json!({"type":"service_tier_change","id":"branch","serviceTier":tier});
        let parent = json!({"type":"message","id":"parent","parentId":"branch"});
        let mut call = codex_63_job();
        call["parentId"] = json!("parent");
        let events = parse_jsonl(&journal(&[branch, parent, call]));
        assert_eq!(
            events[0].speed,
            (tier == "default").then_some(RequestSpeed::Standard),
            "{tier}"
        );
    }
}

#[test]
fn codex_63_independent_tiers_require_original_matching_producer_evidence() {
    let mut fast = codex_63_job();
    fast["runtime"]["version"] = json!("19.8.2");
    fast["parentId"] = json!("fast");
    fast["usage"]["premiumRequests"] = json!(1);
    fast["usage"]["cost"] =
        json!({"input":0.016,"output":0.004,"cacheRead":0.0024,"cacheWrite":0,"total":0.0224});
    let parse = |entry| parse_jsonl(&journal(&[entry])).remove(0);
    for version in ["19.8.2", "19.8.4"] {
        let mut call = fast.clone();
        call["runtime"]["version"] = json!(version);
        let event = parse(call);
        assert_eq!(event.speed, Some(RequestSpeed::Fast));
        assert!(!event.needs_astra_source());
    }
    for (path, value) in [
        ("/runtime/version", json!("19.8.3")),
        ("/usage/premiumRequests", json!(0)),
        ("/usage/premiumRequests", json!(2)),
        ("/usage/premiumRequests", json!("1")),
        ("/usage/premiumRequests", Value::Null),
        ("/usage/cost/total", json!(0.023)),
        ("/usage/cost/cacheWrite", Value::Null),
        ("/usage/totalTokens", json!(4051)),
        ("/api", json!("openai-responses")),
        ("/stopReason", json!("aborted")),
    ] {
        let mut invalid = fast.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        assert_eq!(parse(invalid).speed, None, "{path}");
    }
    let mut swapped = fast.clone();
    swapped["usage"]["cost"]["input"] = json!(0.004);
    swapped["usage"]["cost"]["output"] = json!(0.016);
    assert_eq!(parse(swapped).speed, None);
    let mut write = fast.clone();
    write["usage"]["cacheWrite"] = json!(1);
    write["usage"]["totalTokens"] = json!(4051);
    assert_eq!(parse(write).speed, None);
    for tier in ["flex", "ultrafast"] {
        let branch = json!({"type":"service_tier_change","id":"bad","serviceTier":tier});
        let mut call = fast.clone();
        call["parentId"] = json!("bad");
        assert_eq!(parse_jsonl(&journal(&[branch, call]))[0].speed, None);
    }
    let mut conflict = fast.clone();
    conflict["serviceTier"] = json!("default");
    conflict["service_tier"] = json!("priority");
    assert_eq!(parse(conflict).speed, None);
    let fork = json!({"type":"session","parentSession":"parent",
        "timestamp":"2026-12-12T00:00:00Z"});
    assert_eq!(parse_jsonl(&format!("{fork}\n{fast}"))[0].speed, None);
    let mut standard = fast;
    standard["usage"]["cost"] =
        json!({"input":0.008,"output":0.002,"cacheRead":0.0012,"cacheWrite":0,"total":0.0112});
    assert_eq!(parse(standard.clone()).speed, None);
    standard["usage"]["premiumRequests"] = json!(0);
    assert_eq!(parse(standard).speed, Some(RequestSpeed::Standard));
}

fn codex_62_probe(model: &str, input: u64, output: u64, cached: u64, costs: [f64; 4]) -> Value {
    let [input_cost, output_cost, cache_read_cost, total] = costs;
    json!({
        "type": "model_usage", "parentId": "fast", "purpose": "task-completion-probe",
        "timestamp": "2026-07-12T14:01:00Z", "provider": "openai-codex", "model": model,
        "usage": {"input": input, "output": output, "cacheRead": cached, "cacheWrite": 0,
            "cost": {"input": input_cost, "output": output_cost, "cacheRead": cache_read_cost,
                "cacheWrite": 0, "total": total}}
    })
}

#[test]
fn codex_62_infers_verified_tiers_without_api_long_context_or_launch_rates() {
    for (model, factor, ultrafast) in [
        ("gpt-6.2-astra", 4.0, None),
        ("gpt-6.2-sol", 1.0, Some(6.0)),
    ] {
        for (speed, multiplier) in [
            (RequestSpeed::Standard, Some(1.0)),
            (RequestSpeed::Fast, Some(2.0)),
            (RequestSpeed::Ultrafast, ultrafast),
        ] {
            let Some(multiplier) = multiplier else {
                continue;
            };
            // The merged OMP prompt is 272,001 tokens, but its Codex catalog has no
            // long-context rates. Ordinary cache writes are free in this catalog.
            let scale = factor * multiplier;
            let costs = [0.004 * scale, 0.0001 * scale, 0.027 * scale, 0.0311 * scale];
            let mut call = codex_62_probe(model, 1_997, 10, 270_000, costs);
            call["usage"]["orchestration"] = json!({"input": 3});
            call["usage"]["cacheWrite"] = json!(1);
            call["usage"]["premiumRequests"] = json!((speed != RequestSpeed::Standard) as u64);
            let event = parse_jsonl(&journal(&[call])).remove(0);
            assert_eq!(event.speed, Some(speed), "{model}");
            assert_eq!(
                event.speed_evidence,
                Some(SpeedEvidence::Omp18222Codex62Cost)
            );
            assert_eq!(
                (event.input, event.cache_read, event.cache_write),
                (2_000, 270_000, 1)
            );
        }
    }
}

#[test]
fn codex_62_missing_tier_rejects_bad_or_ambiguous_evidence() {
    let sol = || {
        codex_62_probe(
            "gpt-6.2-sol",
            1_001,
            51,
            60_001,
            [0.002002, 0.00051, 0.0060001, 0.0085121],
        )
    };
    let mut cases = Vec::new();
    for multiplier in [0.0, 0.5, 2.5, 3.0, 8.0] {
        let mut call = sol();
        for bucket in ["input", "output", "cacheRead", "total"] {
            let amount = call["usage"]["cost"][bucket].as_f64().unwrap();
            call["usage"]["cost"][bucket] = json!(amount * multiplier);
        }
        cases.push(call);
    }
    // Astra's catalog does not advertise Ultrafast, even though it has a generic 6x cost entry.
    cases.push(codex_62_probe(
        "gpt-6.2-astra",
        1_001,
        55,
        25_001,
        [0.048048, 0.0132, 0.0600024, 0.1212504],
    ));
    // A near-zero fabricated total can match more than one candidate within tolerance.
    cases.push(codex_62_probe(
        "gpt-6.2-sol",
        0,
        0,
        0,
        [0.0, 0.0, 0.0, 1e-15],
    ));
    for model in ["openai-codex/gpt-6.2-sol", "gpt-6.2-sol-fast"] {
        let mut call = sol();
        call["model"] = json!(model);
        cases.push(call);
    }
    let mut wrong_cost = sol();
    wrong_cost["usage"]["cost"]["input"] = json!(0.00051);
    wrong_cost["usage"]["cost"]["output"] = json!(0.002002);
    cases.push(wrong_cost);
    let mut wrong_total = sol();
    wrong_total["usage"]["cost"]["total"] = json!(0.008);
    cases.push(wrong_total);
    let mut missing_zero_bucket = sol();
    missing_zero_bucket["usage"]["cost"]
        .as_object_mut()
        .unwrap()
        .remove("cacheWrite");
    cases.push(missing_zero_bucket);
    let mut malformed_tokens = codex_62_probe(
        "gpt-6.2-sol",
        0,
        51,
        60_001,
        [0.0, 0.00051, 0.0060001, 0.0065101],
    );
    malformed_tokens["usage"]["input"] = json!("0");
    cases.push(malformed_tokens);
    let mut contradictory_premium = sol();
    contradictory_premium["usage"]["premiumRequests"] = json!(1);
    cases.push(contradictory_premium);
    for tier in [Value::Null, json!("flex"), json!("invalid-tier")] {
        let mut call = sol();
        call["serviceTier"] = tier;
        cases.push(call);
    }
    let mut conflict = sol();
    conflict["serviceTier"] = json!("default");
    conflict["service_tier"] = json!("priority");
    cases.push(conflict);

    for call in cases {
        let event = parse_jsonl(&journal(std::slice::from_ref(&call))).remove(0);
        assert_eq!(event.speed, None, "{call}");
        assert_eq!(event.speed_evidence, None);
    }
    let mut explicit = sol();
    explicit["serviceTier"] = json!("priority");
    let event = parse_jsonl(&journal(&[explicit])).remove(0);
    assert_eq!(event.speed, Some(RequestSpeed::Fast));
    assert_eq!(event.speed_evidence, Some(SpeedEvidence::ExplicitTier));
}

#[test]
fn historical_profiles_require_complete_buckets_and_unambiguous_speed() {
    let call = |model, tokens: [u64; 3], rates: [f64; 3]| {
        let [input, output, cached] = tokens;
        let [ic, oc, cc] =
            std::array::from_fn(|index| tokens[index] as f64 * rates[index] / 1_000_000.0);
        json!({
            "type": "model_usage", "purpose": "title", "parentId": "fast",
            "provider": "openai-codex", "model": model, "timestamp": "2026-12-01T12:00:00Z",
            "usage": {
                "input": input, "output": output, "cacheRead": cached, "cacheWrite": 0,
                "totalTokens": input + output + cached,
                "cost": {"input": ic, "output": oc, "cacheRead": cc, "cacheWrite": 0, "total": ic+oc+cc}
            }
        })
    };
    for (model, tokens, rates, expected) in [
        (
            "gpt-5.6-luna",
            [100, 20, 50],
            [0.2, 1.2, 0.02],
            Some(RequestSpeed::Standard),
        ),
        (
            "gpt-5.6-luna",
            [300_000, 20, 50],
            [0.4, 1.8, 0.04],
            Some(RequestSpeed::Standard),
        ),
        ("gpt-5.6-luna", [300_000, 0, 0], [0.2, 0.0, 0.0], None),
        (
            "gpt-5.6-sol",
            [100, 20, 50],
            [5.0, 30.0, 0.5],
            Some(RequestSpeed::Standard),
        ),
        (
            "gpt-5.6-sol",
            [100, 20, 50],
            [8.0, 40.0, 0.8],
            Some(RequestSpeed::Fast),
        ),
        (
            "gpt-6-sol",
            [100, 20, 50],
            [2.0, 10.0, 0.2],
            Some(RequestSpeed::Standard),
        ),
    ] {
        let event = parse_jsonl(&journal(&[call(model, tokens, rates)])).remove(0);
        assert_eq!(event.speed, expected, "{model} {tokens:?} {rates:?}");
    }

    let mut conflict = call("gpt-5.6-luna", [100, 20, 50], [0.2, 1.2, 0.02]);
    conflict["serviceTier"] = json!("standard");
    conflict["service_tier"] = json!("priority");
    let mut missing = call("gpt-5.6-luna", [100, 0, 50], [0.2, 1.2, 0.02]);
    missing["usage"].as_object_mut().unwrap().remove("output");
    for event in parse_jsonl(&journal(&[conflict, missing])) {
        assert_eq!(event.speed, None);
        let mut legacy = serde_json::to_value(event).unwrap();
        for blocked in [None, Some(false), Some(true)] {
            if let Some(blocked) = blocked {
                legacy["cost_recovery_blocked"] = json!(blocked);
            }
            let mut retained: SessionUsageEvent = serde_json::from_value(legacy.clone()).unwrap();
            retained.recover_retained_speed();
            assert_eq!(retained.speed, None);
        }
    }
}

#[test]
fn assistant_recovers_a_fingerprint_only_without_a_branch_tier() {
    let mut message = auxiliary(100, 20, 1.0);
    message["role"] = json!("assistant");
    message["usage"]["cost"]["cacheRead"] = json!(0);
    message["usage"]["cost"]["cacheWrite"] = json!(0);
    let assistant = |parent| {
        json!({
            "type": "message", "timestamp": message["timestamp"],
            "message": message, "parentId": parent
        })
    };
    let events = parse_jsonl(&journal(&[
        assistant(None),
        assistant(Some("fast")),
        json!({"type": "service_tier_change", "id": "unsupported", "serviceTier": "flex"}),
        assistant(Some("unsupported")),
    ]));
    assert_eq!(events[0].speed, Some(RequestSpeed::Standard));
    assert_eq!(events[1].speed, Some(RequestSpeed::Fast));
    let mut invalid = events[2].clone();
    invalid.recover_retained_speed();
    assert_eq!(invalid.speed, None);
}
