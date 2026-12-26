use super::*;
use crate::providers::omp_usage::retain_home;

const AT: i64 = 1_783_864_800_000; // 2026-07-12T14:00:00Z

// Exercise the same retained observation in both price bases, including the
// request stream consumed by cycle history and the independent activity veto.
fn assert_replayed_request(
    rows: &[Value],
    tokens: u64,
    cost: Option<f64>,
    conflict_end: Option<i64>,
) {
    let directory = tempdir().unwrap();
    let home = directory.path();
    create_databases(home, "a");
    write_session(home, "parent.jsonl", rows);
    let database = home.join("usage.db");
    let now = DateTime::from_timestamp_millis(AT + 10_000).unwrap();
    let mut pricing = crate::pricing::test_bundled_pricing();
    let mut check = |storage: &Storage| {
        let usage = retain_home(storage, home, now, Some("a"), None).unwrap();
        assert!(usage.evidence.complete, "{rows:?}");
        assert_eq!(usage.evidence.activity, [(AT, conflict_end.unwrap_or(AT))]);
        assert_eq!(
            usage.evidence.conflicts,
            conflict_end.map(|end| (AT, end)).as_slice(),
            "{rows:?}"
        );
        assert_eq!(usage.events.len(), 1, "{rows:?}");
        if rows[0]["type"] == "message" {
            assert_eq!(usage.events[0].speed, Some(RequestSpeed::Standard));
        }
        for credits in [false, true] {
            pricing.codex_credit_mode = credits;
            let mut day = DailyUsageAccumulator::default();
            let mut session = DailyUsageAccumulator::default();
            let mut weekly = DailyUsageAccumulator::default();
            let mut requests = Vec::new();
            usage.aggregate_into(
                now,
                &pricing,
                Some(now - chrono::Duration::hours(5)),
                Some(now - chrono::Duration::days(7)),
                &mut day,
                &mut session,
                &mut weekly,
                |_, _, total, amount, unknown, _| requests.push((total, amount, unknown)),
            );
            assert_eq!(
                requests,
                [(tokens, cost, false)],
                "credits={credits}: {rows:?}"
            );
            for accumulator in [day, session, weekly] {
                let history = accumulator.build(now, "test");
                for period in [history.today.unwrap(), history.last_30_days.unwrap()] {
                    assert_eq!(period.tokens, tokens);
                    assert_eq!(period.estimated_cost_usd, cost);
                    assert_eq!(period.estimate_complete, cost.is_some());
                    assert!(period.unknown_models.is_empty());
                }
            }
        }
    };
    let storage = Storage::open(&database).unwrap();
    check(&storage);
    check(&storage);
    let source = fs::canonicalize(home.join("agent/sessions/parent.jsonl")).unwrap();
    fs::remove_file(&source).unwrap();
    storage.remove_log_events("omp", &source).unwrap();
    drop(storage);
    check(&Storage::open(&database).unwrap());
}

fn standard_call(usage: Value) -> Value {
    let mut row = message("metered", "2026-07-12T14:00:00Z");
    row["message"]["model"] = json!("gpt-6-astra");
    row["message"]["serviceTier"] = json!("standard");
    row["message"]["usage"] = usage;
    row
}

#[test]
fn invalid_raw_amounts_keep_proven_tokens_but_cannot_certify_either_price() {
    for (field, proven) in [
        ("input", 10_000),
        ("output", 100_000),
        ("cacheRead", 110_000),
        ("totalTokens", 110_000),
    ] {
        for invalid in [Value::Null, json!(-1), json!(1.5), json!("100000")] {
            let mut usage = json!({"input":100000,"output":10000,"cacheRead":0,"cacheWrite":0});
            usage[field] = invalid;
            assert_replayed_request(&[standard_call(usage)], proven, None, None);
        }
    }
    // A trusted total can preserve display volume, not authenticate a bad
    // bucket, even when the remaining buckets happen to sum to that total.
    for total in [10_000, 110_000] {
        let usage = json!({"input":null,"output":10000,"totalTokens":total});
        assert_replayed_request(&[standard_call(usage)], total, None, None);
    }
    // An unreadable amount with no surviving tokens is not a cancellation.
    assert_replayed_request(&[standard_call(json!({"input":"100000"}))], 0, None, None);
}

#[test]
fn omitted_legacy_buckets_and_totals_are_not_malformed_amounts() {
    for (usage, tokens, cost) in [
        (json!({"input":100000}), 100_000, 1.0),
        (json!({"output":10000}), 10_000, 0.5),
        (json!({"input":100000,"output":10000}), 110_000, 1.5),
    ] {
        assert_replayed_request(&[standard_call(usage)], tokens, Some(cost), None);
    }
}

#[test]
fn duplicate_memory_remains_one_active_zero_cost_request_regardless_of_speed() {
    let mut memory = auxiliary("call", 279, 145);
    memory["purpose"] = json!("memory");
    memory["serviceTier"] = Value::Null;
    assert_replayed_request(&[memory.clone(), memory.clone()], 424, Some(0.0), None);

    memory.as_object_mut().unwrap().remove("serviceTier");
    memory["usage"].as_object_mut().unwrap().remove("cost");
    assert_replayed_request(&[memory.clone(), memory.clone()], 424, Some(0.0), None);

    memory["serviceTier"] = json!("standard");
    let mut fast = memory.clone();
    fast["serviceTier"] = json!("priority");
    let mut copies = [memory, fast];
    assert_replayed_request(&copies, 424, Some(0.0), None);
    copies.reverse();
    assert_replayed_request(&copies, 424, Some(0.0), None);
}

#[test]
fn memory_exclusion_cannot_hide_purpose_metering_or_time_conflicts() {
    let mut memory = auxiliary("call", 279, 145);
    memory["purpose"] = json!("memory");
    memory["responseId"] = json!("same-response");
    memory["serviceTier"] = json!("standard");
    let mut title = memory.clone();
    title["purpose"] = json!("title");
    let mut split = memory.clone();
    split["usage"]["input"] = json!(278);
    split["usage"]["output"] = json!(146);
    let mut later = memory.clone();
    later["timestamp"] = json!(AT + 1_000);
    for (other, end) in [(title, AT), (split, AT), (later, AT + 1_000)] {
        let mut copies = [memory.clone(), other];
        assert_replayed_request(&copies, 424, None, Some(end));
        copies.reverse();
        assert_replayed_request(&copies, 424, None, Some(end));
    }
}
