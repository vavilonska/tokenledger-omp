use super::super::parse_rollout;
use super::*;
use serde_json::json;

fn at(second: u32) -> DateTime<Utc> {
    format!("2026-07-10T08:00:{second:02}Z").parse().unwrap()
}

fn meta(account: &str) -> Value {
    json!({"type":"session_meta", "payload":{"id":"live", "account_id":account}})
}

fn sample(second: u32, percent: u32) -> Value {
    json!({"timestamp":at(second),"type":"event_msg","payload":{
        "type":"token_count","model":"unknown-unpriced","rate_limits":{
            "limit_id":"codex", "primary":{"window_minutes":300,"used_percent":80,"resets_at":at(0).timestamp()+3600},
            "secondary":{"window_minutes":10080,"used_percent":percent,"resets_at":at(0).timestamp()+86400}},
        "info":{"total_token_usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12}}
    }})
}

fn lines(rows: &[Value]) -> String {
    rows.iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn child_quota_starts_after_replay_but_before_duplicate_and_zero_filters() {
    let mut child = meta("a");
    child["payload"]["parent_thread_id"] = json!("parent");
    let mut zero = sample(5, 12);
    zero["payload"]["info"] =
        json!({"last_token_usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}});
    let mut request = sample(6, 13);
    request["payload"]["info"] = json!({"last_token_usage":{"input_tokens":7,"output_tokens":2}});
    let journal = lines(&[
        child,
        sample(0, 99),
        json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"live"}}),
        json!({"type":"event_msg","timestamp":at(3),"payload":{"type":"task_started","turn_id":"one","started_at":at(2).timestamp()}}),
        sample(4, 11),
        zero,
        request,
        json!({"type":"event_msg","timestamp":at(7),"payload":{"type":"task_complete","turn_id":"one"}}),
        json!({"type":"event_msg","timestamp":at(9),"payload":{"type":"task_started","turn_id":"two"}}),
    ]);
    let (events, observed) = parse_rollout(&journal, Some("a"));
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].timestamp, events[0].input), (at(6), 7));
    assert!(observed.complete);
    assert_eq!(
        observed
            .points
            .iter()
            .map(|p| p.percent)
            .collect::<Vec<_>>(),
        [11., 12., 13.]
    );
    let ms = |second| at(second).timestamp_millis();
    assert!(observed.activity.contains(&(ms(2), ms(7))));
    assert!(observed.activity.contains(&(ms(5), ms(5))));
    assert!(observed.activity.contains(&(ms(6), ms(6))));
    assert!(observed.activity.contains(&(ms(9), i64::MAX)));
    assert!(observed.activity.iter().all(|(start, _)| *start >= ms(2)));
}

#[test]
fn only_explicit_main_weekly_windows_with_absolute_resets_are_samples() {
    let mut spark = sample(1, 10);
    spark["payload"]["model"] = Value::Null;
    spark["payload"]["model_name"] = json!("gpt-5.3-codex-spark");
    let (_, excluded) = parse_rollout(&lines(&[meta("a"), spark]), Some("a"));
    assert!(excluded.points.is_empty());
    let mut valid = sample(1, 0);
    let limits = &mut valid["payload"]["rate_limits"];
    limits["primary"] = limits["secondary"].take();
    let (_, observed) = parse_rollout(&lines(&[meta("a"), valid]), Some("a"));
    assert_eq!(
        observed.points,
        vec![Point {
            at_ms: at(1).timestamp_millis(),
            reset_ms: at(0).timestamp_millis() + 86_400_000,
            percent: 0.
        }]
    );
    for (pointer, value) in [
        ("/limit_id", json!("codex_other")),
        ("/limit_name", json!("Spark")),
        ("/secondary/window_minutes", json!(300)),
        ("/secondary/window_minutes", Value::Null),
        ("/secondary/resets_at", Value::Null),
        ("/secondary/resets_at", json!(at(0).timestamp())),
        ("/secondary/resets_at", json!(at(2).timestamp_millis())),
        ("/secondary/resets_at", json!(i64::MAX)),
        ("/secondary/used_percent", json!(-1)),
        ("/secondary/used_percent", json!(101)),
    ] {
        let mut row = sample(1, 10);
        let limits = &mut row["payload"]["rate_limits"];
        limits["limit_name"] = Value::Null;
        limits["secondary"]["reset_after_seconds"] = json!(3600);
        *limits.pointer_mut(pointer).unwrap() = value;
        let (_, observed) = parse_rollout(&lines(&[meta("a"), row]), Some("a"));
        assert!(observed.points.is_empty(), "{pointer}");
    }
}

#[test]
fn creator_aliases_bind_only_consistent_explicit_accounts() {
    let read = |payload: Value, expected| {
        parse_rollout(
            &lines(&[
                json!({"type":"session_meta","payload":payload}),
                sample(1, 10),
            ]),
            expected,
        )
    };
    for payload in [
        json!({"id":"live","account_scoped":true,"creator_account_id":"a"}),
        json!({"id":"live","creatorAccountId":" a "}),
        json!({"id":"live","accountId":"a","creatorAccountId":"a","creator_account_id":"a"}),
    ] {
        let (events, proof) = read(payload, Some("a"));
        assert_eq!(events[0].total, 12);
        assert!(proof.complete);
        assert_eq!(proof.points[0].percent, 10.);
    }
    for payload in [
        json!({"id":"live","account_id":"b","creatorAccountId":"a"}),
        json!({"id":"live","creator_account_id":"a","creatorAccountId":"b"}),
        json!({"id":"live","creator_account_id":"b","creatorAccountId":"a"}),
        json!({"id":"live","accountId":"a","creator_account_id":"  "}),
        json!({"id":"live","creatorAccountId":42,"chatgpt_account_id":"a"}),
    ] {
        let (events, proof) = read(payload, Some("a"));
        assert!(events.is_empty() && !proof.complete && proof.points.is_empty());
    }
    for payload in [
        json!({"id":"live","account_scoped":true}),
        json!({"id":"live","creator_account_id":null}),
    ] {
        let (events, proof) = read(payload, Some("a"));
        assert_eq!(events[0].total, 12);
        assert!(!proof.complete && proof.points.is_empty());
    }
    let (_, proof) = read(json!({"id":"live","creator_account_id":"a"}), None);
    assert!(!proof.complete && proof.points.is_empty());
    let mut other = sample(1, 10);
    other["payload"]["creatorAccountId"] = json!("a");
    let (events, proof) = parse_rollout(&lines(&[meta("b"), other]), Some("a"));
    assert!(events.is_empty() && !proof.complete && proof.points.is_empty());
}

#[test]
fn creator_upgrade_reparses_an_unchanged_live_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let home = [dir.path().to_path_buf()];
    let file = dir.path().join("sessions/live.jsonl");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let header = json!({"type":"session_meta","payload":{
        "id":"live","creator_account_id":"a","account_scoped":true
    }});
    std::fs::write(&file, lines(&[header, sample(1, 10)])).unwrap();
    let db = dir.path().join("usage.db");
    let read =
        |store: &Storage| scan(store, &home, Some("scope"), Some("a"), None, at(59)).unwrap();
    let store = Storage::open(&db).unwrap();
    let (original, proof, _) = read(&store);
    // v5 knew the file stamp but not this creator. It retained usage, not
    // the account claim or the quota point.
    store
        .codex_refresh(|db| {
            db.execute_batch(
                "UPDATE log_file_cache SET events_json=json_remove(
               json_set(events_json,'$.blocks_version',5,'$.complete',json('false')),'$.settled');
             UPDATE codex_rollout_days SET payload=json_remove(
               json_set(payload,'$.points',json('[]')),'$.claims');",
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);
    let (events, upgraded, _) = read(&Storage::open(&db).unwrap());
    assert_eq!(events, original);
    assert!(upgraded.complete && upgraded.conflicts.is_empty());
    assert_eq!(upgraded.points, proof.points);
    assert_eq!(upgraded.points[0].percent, 10.);
}

#[test]
fn missing_incomplete_receipt_bounds_one_gap_without_certifying_its_history() {
    use crate::providers::codex::observations;
    use chrono::Duration;
    for detached in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let home = [dir.path().to_path_buf()];
        let file = dir.path().join("sessions/old.jsonl");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let old = at(1) - Duration::days(90);
        let cut = at(0) - Duration::days(40);
        let unknown = json!({"type":"session_meta","payload":{"id":"old","account_scoped":true}});
        std::fs::write(
            &file,
            lines(&[
                unknown,
                task(old, "task_started", "old"),
                timed_sample(old, 20, 10),
                task(old + Duration::seconds(1), "task_complete", "old"),
            ]),
        )
        .unwrap();
        let store = Storage::open(&db).unwrap();
        let read = |store: &Storage, cut, now| {
            scan(store, &home, Some("scope"), Some("a"), cut, now).unwrap()
        };
        let (retained, original, _) = read(&store, None, at(1));
        assert!(!original.complete && original.points.is_empty());
        assert_eq!(retained.len(), 1);
        store
            .codex_refresh(|db| {
                // A v5 detached receipt kept pending=true after dropping OPEN_DAY.
                db.execute(
                    "UPDATE log_file_cache SET events_json=json_remove(
                   json_set(events_json,'$.blocks_version',5,'$.detached',json(?1),
                     '$.pending',json(?1)),'$.settled')",
                    [if detached { "true" } else { "false" }],
                )?;
                Ok(())
            })
            .unwrap();
        seal_before(&store, cut);
        std::fs::remove_file(file).unwrap();
        let record = |store: &Storage, codex: &Evidence, now: DateTime<Utc>| {
            let idle = Evidence {
                complete: true,
                ..Evidence::default()
            };
            store.codex_refresh(|db| {
                observations::observe(db, "scope", observations::Scan {
                    now: now.timestamp_millis(), codex, live: &[], omp: &idle, pi: &idle,
                })?;
                Ok(db.query_row(
                    "SELECT last_ms, through_ms FROM quota_gaps JOIN quota_coverage
                     USING(identity_key,source) WHERE identity_key='scope' AND source='codex_jsonl'",
                    [], |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
                )?)
            }).unwrap()
        };
        let (events, lost, actual) = read(&store, Some(cut), at(2));
        assert_eq!(actual, None);
        assert!(!lost.complete);
        assert_eq!(events, retained);
        assert_eq!(record(&store, &lost, at(2)), (None, None));
        drop(store);
        let store = Storage::open(&db).unwrap();
        let (events, restored, _) = read(&store, None, at(3));
        assert!(restored.complete);
        assert_eq!(events, retained);
        assert_eq!(restored.activity, original.activity);
        assert!(restored.points.is_empty() && restored.links.is_empty());
        assert_eq!(
            restored.conflicts,
            [(old.timestamp_millis(), old.timestamp_millis())]
        );
        assert_eq!(
            record(&store, &restored, at(3)),
            (
                Some(at(3).timestamp_millis() - 1),
                Some(at(3).timestamp_millis())
            )
        );
        seal_before(&store, cut);
        let (events, rolling, actual) = read(&store, Some(cut), at(4));
        assert_eq!(actual, Some(cut));
        assert!(rolling.complete && rolling.conflicts.is_empty() && events.is_empty());
    }
}

#[test]
fn recent_unproved_write_stays_untrusted_even_when_the_replay_cut_moves() {
    use chrono::Duration;
    let dir = tempfile::tempdir().unwrap();
    let home = [dir.path().to_path_buf()];
    std::fs::create_dir(dir.path().join("sessions")).unwrap();
    let store = Storage::open(&dir.path().join("usage.db")).unwrap();
    let (events, _) = parse_rollout(&lines(&[meta("a"), sample(1, 10)]), Some("a"));
    store
        .record_usage_events(PROVIDER, "scope", 1, &events, event_key)
        .unwrap();
    let boundary = at(1) + Duration::milliseconds(STALE_OPEN_MS);
    let read = |cut, now| scan(&store, &home, Some("scope"), Some("a"), cut, now).unwrap();
    let (_, recent, _) = read(None, boundary);
    assert!(!recent.complete);
    assert_eq!(
        recent.conflicts,
        [(at(1).timestamp_millis(), at(1).timestamp_millis())]
    );
    let cut = at(1) + Duration::minutes(20);
    seal_before(&store, cut);
    let (retained, old, actual) = read(Some(cut), boundary + Duration::milliseconds(1));
    assert_eq!(actual, None);
    assert_eq!(retained, events);
    assert!(old.complete && old.points.is_empty());
    assert_eq!(old.conflicts, recent.conflicts);
}

#[test]
fn missing_directory_and_read_errors_cannot_settle_a_live_open_block() {
    let dir = tempfile::tempdir().unwrap();
    let home = [dir.path().join("home")];
    let sessions = home[0].join("sessions");
    let file = sessions.join("pending.jsonl");
    std::fs::create_dir_all(&sessions).unwrap();
    let store = Storage::open(&dir.path().join("usage.db")).unwrap();
    let read = || {
        scan(&store, &home, Some("scope"), Some("a"), None, at(59))
            .unwrap()
            .1
    };
    std::fs::write(
        &file,
        lines(&[meta("a"), task(at(1), "turn_started", "live")]),
    )
    .unwrap();
    let active = read();
    assert_eq!(active.activity, [(at(1).timestamp_millis(), i64::MAX)]);
    std::fs::write(&file, [0xff]).unwrap();
    let unreadable = read();
    assert!(!unreadable.complete);
    assert_eq!(unreadable.links, active.links);
    std::fs::rename(&home[0], dir.path().join("offline")).unwrap();
    let offline = read();
    assert!(!offline.complete);
    assert_eq!(offline.activity, active.activity);
    std::fs::create_dir_all(&sessions).unwrap();
    let lost = read();
    assert!(!lost.complete && lost.links.is_empty() && lost.activity.is_empty());
    assert!(read().complete);
    std::fs::write(
        &file,
        lines(&[meta("a"), task(at(5), "turn_started", "new")]),
    )
    .unwrap();
    assert_eq!(read().activity, [(at(5).timestamp_millis(), i64::MAX)]);
}

#[test]
fn missing_binding_untrusted_times_and_invalid_rows_never_prove_silence() {
    let row = sample(1, 10);
    let (events, unknown) = parse_rollout(&row.to_string(), Some("a"));
    assert_eq!(events[0].total, 12);
    assert!(!unknown.complete && unknown.points.is_empty());
    let mut simultaneous = row.clone();
    simultaneous["payload"]["info"] = json!({"last_token_usage":{"input_tokens":1}});
    let (_, ambiguous) = parse_rollout(
        &lines(&[meta("a"), simultaneous.clone(), simultaneous]),
        Some("a"),
    );
    assert_eq!(
        ambiguous.conflicts,
        [(at(1).timestamp_millis(), at(1).timestamp_millis())]
    );
    let mut foreign = row.clone();
    foreign["payload"]["rate_limits"]["account_id"] = json!("b");
    let (events, conflict) = parse_rollout(&lines(&[meta("a"), foreign]), Some("a"));
    assert!(events.is_empty() && conflict.points.is_empty() && !conflict.complete);
    let turn = json!({"type":"turn_context","payload":{"account_id":"b"}});
    let (events, conflict) = parse_rollout(&lines(&[meta("a"), turn, row.clone()]), Some("a"));
    assert!(events.is_empty() && conflict.points.is_empty() && !conflict.complete);
    let mut passive = row.clone();
    passive["payload"]["info"] = Value::Null;
    passive["payload"]["chatgpt_account_id"] = json!("a");
    let (events, observed) = parse_rollout(&passive.to_string(), Some("a"));
    assert!(events.is_empty() && observed.activity.is_empty());
    assert_eq!(observed.points[0].percent, 10.);
    for time in [Value::Null, json!("2026-07-10T08:00:01"), json!("invalid")] {
        let mut invalid = row.clone();
        invalid["timestamp"] = time;
        let (_, observed) = parse_rollout(&lines(&[meta("a"), invalid]), Some("a"));
        assert!(!observed.complete && observed.points.is_empty());
    }
    let (_, partial) = parse_rollout(&format!("{}\n{{", lines(&[meta("a"), row])), Some("a"));
    assert!(!partial.complete);
    assert_eq!(partial.points[0].at_ms, at(1).timestamp_millis());
}

#[test]
fn replay_after_v11_and_restart_preserves_source_times_and_first_owner() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let sessions = home.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let path = sessions.join("rollout.jsonl");
    std::fs::write(&path, lines(&[meta("a"), sample(0, 10), sample(1, 11)])).unwrap();
    let path = std::fs::canonicalize(path).unwrap();
    let db = dir.path().join("usage.db");
    let storage = Storage::open(&db).unwrap();
    let fp = LogFileFingerprint::from_metadata(&std::fs::metadata(&path).unwrap()).unwrap();
    storage
        .save_log_events(
            PROVIDER,
            &path,
            fp.size,
            fp.modified_nanos,
            r#"{"schema_version":11,"events":[]}"#,
        )
        .unwrap();
    let read = |store: &Storage, identity, expected| {
        let (events, evidence, _) = scan(
            store,
            std::slice::from_ref(&home),
            Some(identity),
            Some(expected),
            None,
            at(59),
        )
        .unwrap();
        (events, evidence)
    };
    let (first, evidence) = read(&storage, "scope-a", "a");
    assert_eq!(first.len(), 1);
    assert!(evidence.complete);
    assert_eq!(
        evidence.points.iter().map(|p| p.at_ms).collect::<Vec<_>>(),
        [at(0).timestamp_millis(), at(1).timestamp_millis()]
    );
    // Simulate interruption after committing facts but before publishing the checkpoint.
    storage.remove_log_events(PROVIDER, &path).unwrap();
    let (again, replayed) = read(&storage, "scope-a", "a");
    assert_eq!(first, again);
    assert_eq!(replayed.points, evidence.points);
    assert_eq!(read(&storage, "scope-a", "a").1.points, evidence.points);
    let (other, unowned) = read(&storage, "scope-b", "b");
    assert!(other.is_empty() && unowned.points.is_empty() && !unowned.complete);
    let (prior, mismatch) = read(&storage, "scope-a", "b");
    assert_eq!(prior, first);
    assert!(mismatch.points.is_empty() && !mismatch.complete);
    assert_eq!(read(&storage, "scope-a", "a").1.points, evidence.points);
    drop(storage);
    std::fs::remove_file(path).unwrap();
    let storage = Storage::open(&db).unwrap();
    let (retained, recovered) = read(&storage, "scope-a", "a");
    assert_eq!(retained, first);
    assert_eq!(recovered.points, evidence.points);
    assert!(read(&storage, "scope-b", "b").1.points.is_empty());
}

#[test]
fn conflicting_copies_unreadable_files_and_discovery_errors_block_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let sessions = home.join("sessions");
    let store = Storage::open(&dir.path().join("usage.db")).unwrap();
    let read = || {
        let (events, evidence, _) = scan(
            &store,
            std::slice::from_ref(&home),
            Some("scope"),
            Some("a"),
            None,
            at(59),
        )
        .unwrap();
        (events, evidence)
    };
    assert!(!read().1.complete);
    std::fs::create_dir_all(&sessions).unwrap();
    let file = sessions.join("rollout.jsonl");
    std::fs::write(&file, lines(&[meta("a"), sample(1, 10)])).unwrap();
    let copy = sessions.join("copy.jsonl");
    std::fs::copy(&file, &copy).unwrap();
    let (events, valid) = read();
    assert!(valid.complete);
    assert_eq!(events.len(), 1);
    assert_eq!(valid.points.len(), 1);
    let mut revised = sample(1, 10);
    revised["payload"]["info"]["total_token_usage"] =
        json!({"input_tokens":20,"output_tokens":2,"total_tokens":22});
    std::fs::write(&copy, lines(&[meta("a"), revised])).unwrap();
    let (_, conflict) = read();
    assert_eq!(
        conflict.conflicts,
        [(at(1).timestamp_millis(), at(1).timestamp_millis())]
    );
    std::fs::write(&copy, [0xff]).unwrap();
    let (retained, partial) = read();
    assert!(!partial.complete);
    assert_eq!(retained.len(), 1);
    assert_eq!(partial.points[0].percent, 10.);
}

fn seal_before(store: &Storage, cut: DateTime<Utc>) {
    use crate::storage::codex_archive::{checkpoint, Replay};
    let cycle = serde_json::from_value(json!({
        "startedAt": cut - chrono::Duration::weeks(1),
        "endedAt": cut,
        "scheduledResetAt": cut,
        "usage": {"tokens": 12, "estimateComplete": true}
    }))
    .unwrap();
    let request = Replay {
        id: "scope",
        pricing: "card",
        native: &[],
    };
    store
        .codex_refresh(|db| {
            checkpoint(
                db,
                &request,
                Some("other-source"),
                cut + chrono::Duration::days(45),
                &[cycle],
            )?;
            Ok(())
        })
        .unwrap();
}

fn timed_sample(time: DateTime<Utc>, percent: u32, tokens: u32) -> Value {
    let mut row = sample(0, percent);
    row["timestamp"] = json!(time);
    row["payload"]["rate_limits"]["secondary"]["resets_at"] = json!(time.timestamp() + 86400);
    row["payload"]["info"] = json!({"last_token_usage":{"input_tokens":tokens,"output_tokens":2,"total_tokens":tokens+2}});
    row
}

#[test]
fn new_database_rolls_across_months_and_reopens_for_late_facts_and_quota_only_changes() {
    use chrono::Duration;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sessions/long.jsonl");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let db = dir.path().join("usage.db");
    let home = [dir.path().to_path_buf()];
    let read =
        |store: &Storage, cut| scan(store, &home, Some("scope"), Some("a"), cut, at(59)).unwrap();
    let old = at(0) - Duration::days(110);
    let cut = at(0) + Duration::milliseconds(850);
    let boundary = cut - Duration::minutes(10);
    let recent = at(0) + Duration::days(37);
    let mut rows = vec![
        meta("a"),
        timed_sample(old, 10, 10),
        timed_sample(boundary - Duration::milliseconds(1), 20, 20),
        timed_sample(boundary, 30, 30),
        timed_sample(recent, 40, 40),
    ];
    std::fs::write(&file, lines(&rows)).unwrap();
    let store = Storage::open(&db).unwrap();
    let (all, evidence, actual) = read(&store, Some(cut));
    assert!(evidence.complete && actual.is_none());
    assert_eq!(all.len(), 4);
    seal_before(&store, cut);
    drop(store);

    let store = Storage::open(&db).unwrap();
    let (suffix, evidence, actual) = read(&store, Some(cut));
    assert!(evidence.complete);
    assert_eq!(actual, Some(cut));
    assert_eq!(suffix.len(), 2);
    assert_eq!(suffix.iter().map(|e| e.total).sum::<u64>(), 74);
    assert_eq!(
        evidence
            .points
            .iter()
            .map(|p| p.percent)
            .collect::<Vec<_>>(),
        [30., 40.]
    );
    assert_eq!(
        evidence.activity,
        [boundary, recent].map(|at| (at.timestamp_millis(), at.timestamp_millis()))
    );

    // Appending to a long-lived session leaves its sealed days alone.
    rows.push(timed_sample(recent + Duration::seconds(1), 41, 50));
    std::fs::write(&file, lines(&rows)).unwrap();
    let (suffix, _, actual) = read(&store, Some(cut));
    assert_eq!((suffix.len(), actual), (3, Some(cut)));
    // The token journal is unchanged. A new old point must still reopen the
    // archive and be available again after interruption before assessment.
    let mut passive = timed_sample(old + Duration::seconds(1), 11, 0);
    passive["payload"]["info"] = Value::Null;
    rows.push(passive);
    std::fs::write(&file, lines(&rows)).unwrap();
    let (all, evidence, actual) = read(&store, Some(cut));
    assert_eq!((all.len(), actual), (5, None));
    assert_eq!(evidence.points[1].percent, 11.);
    drop(store);
    let store = Storage::open(&db).unwrap();
    let (restored, again, actual) = read(&store, Some(cut));
    assert_eq!(actual, None);
    assert_eq!(restored, all);
    assert_eq!(again.points, evidence.points);
    seal_before(&store, cut);
    rows[1] = timed_sample(old, 10, 1000);
    std::fs::write(&file, lines(&rows)).unwrap();
    let (corrected, evidence, actual) = read(&store, Some(cut));
    assert!(evidence.complete);
    assert_eq!((corrected.len(), actual), (5, None));
    assert_eq!(
        corrected.iter().find(|e| e.timestamp == old).unwrap().total,
        1002
    );
}

#[test]
fn rolling_coverage_distinguishes_unknown_ownership_from_localized_conflicts() {
    for unowned in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let db = dir.path().join("usage.db");
        let home = [dir.path().to_path_buf()];
        let read = |store: &Storage, cut| {
            scan(store, &home, Some("scope"), Some("a"), cut, at(59)).unwrap()
        };
        let old = at(1) - chrono::Duration::days(100);
        let roll = timed_sample(old, 50, 20);
        if unowned {
            std::fs::write(sessions.join("archive.jsonl"), roll.to_string()).unwrap();
        } else {
            std::fs::write(sessions.join("archive.jsonl"), lines(&[meta("a"), roll])).unwrap();
            std::fs::write(
                sessions.join("revision.jsonl"),
                lines(&[meta("a"), timed_sample(old, 50, 30)]),
            )
            .unwrap();
        }
        std::fs::write(
            sessions.join("recent.jsonl"),
            lines(&[meta("a"), sample(1, 60)]),
        )
        .unwrap();
        let store = Storage::open(&db).unwrap();
        let initial = read(&store, None).1;
        assert_eq!(initial.complete, !unowned);
        if !unowned {
            assert_eq!(
                initial.conflicts,
                [(old.timestamp_millis(), old.timestamp_millis())]
            );
        }
        let cut = at(0) - chrono::Duration::days(40);
        seal_before(&store, cut);
        drop(store);
        let store = Storage::open(&db).unwrap();
        let (events, evidence, actual) = read(&store, Some(cut));
        assert_eq!(actual, Some(cut));
        assert_eq!(events.len(), 1);
        assert_eq!(evidence.points.len(), 1);
        assert_eq!(evidence.complete, !unowned);
        std::fs::write(
            sessions.join("recent.jsonl"),
            lines(&[meta("a"), sample(1, 60), timed_sample(at(3), 61, 7)]),
        )
        .unwrap();
        let (events, updated, actual) = read(&store, Some(cut));
        assert_eq!((events.len(), actual), (2, Some(cut)));
        assert_eq!(updated.complete, !unowned);
    }
}

fn task(at: DateTime<Utc>, kind: &str, turn: &str) -> Value {
    json!({"type":"event_msg","timestamp":at,"payload":{"type":kind,"turn_id":turn}})
}

#[test]
fn only_same_turn_metering_renews_an_old_open_across_restarts() {
    use chrono::Duration;
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let home = [dir.path().to_owned()];
    let file = dir.path().join("sessions/long.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let db = dir.path().join("usage.db");
    let start = at(1);
    let last = start + Duration::hours(12);
    let expires = last + Duration::milliseconds(STALE_OPEN_MS);
    let begin = task(start, "task_started", "long");
    let mut count = timed_sample(last, 10, 10);
    count["payload"]["turn_id"] = json!("other");
    fs::write(&file, lines(&[meta("a"), begin.clone(), count.clone()])).unwrap();
    let read = |store: &Storage, now| {
        scan(store, &home, Some("scope"), Some("a"), None, now)
            .unwrap()
            .1
    };
    let store = Storage::open(&db).unwrap();
    let unrelated = read(&store, last);
    assert!(unrelated.active_open.is_empty());
    count["payload"]["turn_id"] = json!("long");
    fs::write(&file, lines(&[meta("a"), begin.clone(), count.clone()])).unwrap();
    let active = read(&store, last);
    assert!(active.active_open.contains(&start.timestamp_millis()));
    assert_eq!(active.links, unrelated.links);
    drop(store);
    let store = Storage::open(&db).unwrap();
    assert_eq!(read(&store, expires).active_open, active.active_open);
    assert!(read(&store, expires + Duration::milliseconds(1))
        .active_open
        .is_empty());
    let end = task(expires, "task_complete", "long");
    fs::write(&file, lines(&[meta("a"), begin, count, end])).unwrap();
    let completed = read(&store, expires);
    assert!(completed.active_open.is_empty());
    assert_eq!(completed.links[0].0, start.timestamp_millis());
    assert_eq!(completed.links[0].1, expires.timestamp_millis());
    assert_eq!(completed.links[0].2, active.links[0].2);
}

#[test]
fn only_the_same_session_turn_and_source_can_prove_completion_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let x = sessions.join("x.jsonl");
    let y = sessions.join("y.jsonl");
    let home = [dir.path().to_path_buf()];
    let db = dir.path().join("usage.db");
    let read = |store: &Storage| {
        scan(store, &home, Some("scope"), Some("a"), None, at(59))
            .unwrap()
            .1
    };
    let begin = task(at(1), "task_started", "source-turn");
    let end = task(at(5), "task_complete", "source-turn");
    std::fs::write(&x, lines(&[meta("a"), begin.clone()])).unwrap();
    let store = Storage::open(&db).unwrap();
    let pending = read(&store);
    assert_eq!(pending.links.len(), 1);
    let digest = &pending.links[0].2;
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(pending.links[0].1, i64::MAX);
    drop(store);
    let store = Storage::open(&db).unwrap();
    assert_eq!(read(&store).links, pending.links);

    // Even a byte-for-byte copy of the original start in Y is not X.
    std::fs::write(&y, lines(&[meta("a"), begin.clone(), end.clone()])).unwrap();
    let parallel = read(&store);
    assert_eq!(parallel.links.len(), 2);
    assert_ne!(&parallel.links[0].2, digest);
    assert_eq!(&parallel.links[1].2, digest);
    std::fs::remove_file(&x).unwrap();
    let detached = read(&store);
    assert!(!detached.complete);
    assert_eq!(detached.links, parallel.links[..1]);
    drop(store);
    let store = Storage::open(&db).unwrap();
    assert_eq!(read(&store).links, detached.links);
    let mut another = meta("a");
    another["payload"]["id"] = json!("different-session");
    std::fs::write(&x, lines(&[another, begin.clone(), end.clone()])).unwrap();
    assert!(read(&store).links.iter().all(|l| &l.2 != digest));
    std::fs::write(
        &x,
        lines(&[
            meta("a"),
            task(at(1), "turn_started", "different-turn"),
            task(at(5), "turn_aborted", "different-turn"),
        ]),
    )
    .unwrap();
    assert!(read(&store).links.iter().all(|l| &l.2 != digest));
    std::fs::write(&x, lines(&[meta("a"), begin, end])).unwrap();
    let completed = read(&store);
    assert!(completed.links.contains(&(
        at(1).timestamp_millis(),
        at(5).timestamp_millis(),
        digest.clone()
    )));
    std::fs::remove_file(x).unwrap();
    std::fs::remove_file(y).unwrap();
    let retained = read(&store);
    assert_eq!(retained.activity, completed.activity);
    assert_eq!(retained.links, completed.links);
}

#[test]
fn missing_credentials_do_not_generate_a_repair_link_or_hide_future_activity() {
    for (header, turn) in [
        (meta("a"), " "),
        (
            json!({"type":"session_meta","payload":{"account_id":"a"}}),
            "turn",
        ),
        (
            json!({"type":"session_meta","payload":{"id":"session"}}),
            "turn",
        ),
    ] {
        let future = at(0) + chrono::Duration::days(800);
        let (_, evidence) = parse_rollout(
            &lines(&[
                header,
                task(at(1), "turn_started", turn),
                task(future, "turn_completed", turn),
            ]),
            Some("a"),
        );
        assert!(evidence.links.is_empty());
        assert_eq!(
            evidence.activity,
            [(at(1).timestamp_millis(), future.timestamp_millis())]
        );
    }
}

#[test]
fn changes_to_unpriced_activity_reopen_the_closed_guard_but_not_an_unrelated_suffix() {
    use chrono::Duration;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sessions/guard.jsonl");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, meta("a").to_string()).unwrap();
    let db = dir.path().join("usage.db");
    let home = [dir.path().to_path_buf()];
    let cut = at(0);
    let through = cut + Duration::minutes(10);
    let read = |store: &Storage| {
        let (events, evidence, actual) =
            scan(store, &home, Some("scope"), Some("a"), Some(cut), at(59)).unwrap();
        assert!(events.is_empty());
        (evidence, actual)
    };
    let mut rows = vec![meta("a"), task(through, "turn_started", "edge")];
    let store = Storage::open(&db).unwrap();
    assert_eq!(read(&store).1, None);
    seal_before(&store, cut);
    std::fs::write(&file, lines(&rows)).unwrap();
    let (pending, actual) = read(&store);
    assert_eq!(actual, None);
    assert_eq!(pending.activity, [(through.timestamp_millis(), i64::MAX)]);
    drop(store);
    let store = Storage::open(&db).unwrap();
    let (reopened, actual) = read(&store);
    assert_eq!(actual, None);
    assert_eq!(reopened.links, pending.links);
    seal_before(&store, cut);
    rows.push(task(through + Duration::seconds(2), "turn_aborted", "edge"));
    std::fs::write(&file, lines(&rows)).unwrap();
    let (closed, actual) = read(&store);
    assert_eq!(actual, None);
    assert_eq!(closed.links[0].2, pending.links[0].2);
    seal_before(&store, cut);
    // Same UTC day, unrelated to the closed guard by exactly one millisecond.
    rows.push(task(
        through + Duration::milliseconds(1),
        "task_started",
        "later",
    ));
    rows.push(task(
        through + Duration::seconds(4),
        "task_complete",
        "later",
    ));
    std::fs::write(&file, lines(&rows)).unwrap();
    let (both, actual) = read(&store);
    assert_eq!(actual, Some(cut));
    assert_eq!(both.links.len(), 2);
    rows[2] = task(through + Duration::seconds(3), "turn_completed", "edge");
    std::fs::write(&file, lines(&rows)).unwrap();
    assert_eq!(read(&store).1, None);
    seal_before(&store, cut);
    rows.drain(1..3);
    std::fs::write(&file, lines(&rows)).unwrap();
    let (remaining, actual) = read(&store);
    assert_eq!(actual, None);
    assert_eq!(remaining.links.len(), 1);
    assert_eq!(remaining.links[0], both.links[1]);
    rows.push(task(through, "turn_started", "missing"));
    std::fs::write(&file, lines(&rows)).unwrap();
    assert_eq!(read(&store).0.links.len(), 2);
    seal_before(&store, cut);
    std::fs::remove_file(&file).unwrap();
    let (missing, actual) = read(&store);
    assert_eq!(actual, None);
    assert!(!missing.complete);
    assert_eq!(missing.links, remaining.links);
    drop(store);
    let store = Storage::open(&db).unwrap();
    assert_eq!(read(&store).1, None);
    seal_before(&store, cut);
    let (stable, actual) = read(&store);
    assert_eq!(actual, Some(cut));
    assert_eq!(stable.activity, remaining.activity);
}

#[test]
fn missing_legacy_rollout_retains_activity_without_minting_completion_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sessions/legacy.jsonl");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let db = dir.path().join("usage.db");
    let home = [dir.path().to_path_buf()];
    let read = |store: &Storage| {
        scan(store, &home, Some("scope"), Some("a"), None, at(59))
            .unwrap()
            .1
    };
    std::fs::write(
        &file,
        lines(&[
            meta("a"),
            task(at(1), "task_started", "closed"),
            task(at(2), "task_complete", "closed"),
            task(at(3), "task_started", "unclosed"),
        ]),
    )
    .unwrap();
    let store = Storage::open(&db).unwrap();
    assert_eq!(read(&store).links.len(), 2);
    store
        .codex_refresh(|db| {
            db.execute_batch(
                "UPDATE log_file_cache SET events_json=json_remove(
                json_set(events_json,'$.blocks_version',1),'$.pending','$.detached'
             ) WHERE provider_id='codex';
             UPDATE codex_rollout_days SET payload=json_remove(payload,'$.links');",
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);
    std::fs::remove_file(file).unwrap();
    let store = Storage::open(&db).unwrap();
    let recovered = read(&store);
    assert!(!recovered.complete);
    assert_eq!(
        recovered.activity,
        [(at(1).timestamp_millis(), at(2).timestamp_millis())]
    );
    assert!(recovered.links.is_empty());
}

fn replace_preserving_metadata(path: &Path, data: &str) {
    use std::fs;
    let before = fs::metadata(path).unwrap();
    let replacement = path.with_extension("replacement");
    assert!(data.len() <= before.len() as usize);
    fs::write(
        &replacement,
        format!("{data:width$}", width = before.len() as usize),
    )
    .unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    fs::rename(replacement, path).unwrap();
    assert_eq!(
        LogFileFingerprint::from_metadata(&before),
        LogFileFingerprint::from_metadata(&fs::metadata(path).unwrap())
    );
}

#[test]
fn preserved_metadata_replacement_reopens_guard_without_rejournaling_unchanged_logs() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let changed = sessions.join("sync.jsonl");
    let unchanged = sessions.join("retained.jsonl");
    let home = [dir.path().to_path_buf()];
    let db = dir.path().join("usage.db");
    let cut = at(0);
    let edge = cut + chrono::Duration::minutes(10);
    let read =
        |store: &Storage| scan(store, &home, Some("scope"), Some("a"), Some(cut), at(59)).unwrap();
    let journal = |begin| {
        lines(&[
            meta("a"),
            task(begin, "task_started", "sync-turn"),
            task(
                edge + chrono::Duration::seconds(2),
                "task_complete",
                "sync-turn",
            ),
        ])
    };
    fs::write(
        &changed,
        format!("{:512}", journal(edge + chrono::Duration::seconds(1))),
    )
    .unwrap();
    fs::write(&unchanged, lines(&[meta("a"), sample(1, 10)])).unwrap();
    let store = Storage::open(&db).unwrap();
    let (original, initial, _) = read(&store);
    assert!(initial.complete);
    assert_eq!(original[0].total, 12);
    seal_before(&store, cut);
    // Only the unrelated rollout has token facts. Both native receipts and
    // the journal survive reopen; a whole-archive replay would hit this veto.
    store
        .codex_refresh(|db| {
            db.execute_batch(
                "CREATE TRIGGER frozen_native BEFORE INSERT ON local_usage_events
             WHEN NEW.provider_id='codex' BEGIN SELECT RAISE(ABORT,'sealed'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);

    let old = File::open(&changed).unwrap();
    let checked = Revision::read(&old).unwrap();
    replace_preserving_metadata(&changed, &journal(edge));
    assert!(!checked.current(&old, &changed));
    // Even a fresh observation of the still-open old handle is insufficient:
    // the path now resolves to another file of identical length and mtime.
    assert!(!Revision::read(&old).unwrap().current(&old, &changed));
    let store = Storage::open(&db).unwrap();
    let (events, revised, actual) = read(&store);
    assert_eq!(events, original);
    assert_eq!(actual, None);
    assert_eq!(revised.links[0].0, edge.timestamp_millis());
    seal_before(&store, cut);
    replace_preserving_metadata(
        &changed,
        &lines(&[meta("a"), task(edge, "task_started", "sync-turn")]),
    );
    let (_, pending, actual) = read(&store);
    assert_eq!(actual, None);
    assert_eq!(pending.links[0].1, i64::MAX);
    assert!(pending
        .activity
        .contains(&(edge.timestamp_millis(), i64::MAX)));
    seal_before(&store, cut);
    drop(store);
    let store = Storage::open(&db).unwrap();
    let (events, warm, actual) = read(&store);
    assert_eq!(events, original);
    assert_eq!(actual, Some(cut));
    assert_eq!(warm.links, pending.links);
    replace_preserving_metadata(&changed, &journal(edge));
    let (_, finished, actual) = read(&store);
    assert_eq!(actual, None);
    assert_eq!(finished.links, revised.links);
}

#[test]
fn a_live_unstamped_receipt_cannot_certify_the_current_rollout() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let file = sessions.join("legacy.jsonl");
    fs::write(&file, format!("{:512}", meta("a").to_string())).unwrap();
    let db = dir.path().join("usage.db");
    let read = |store: &Storage| {
        scan(
            store,
            &[dir.path().to_path_buf()],
            Some("scope"),
            Some("a"),
            None,
            at(59),
        )
        .unwrap()
        .1
    };
    let store = Storage::open(&db).unwrap();
    assert!(read(&store).activity.is_empty());
    store.codex_refresh(|db| {
        db.execute_batch("UPDATE log_file_cache SET events_json=json_remove(events_json,'$.file_proof') WHERE provider_id='codex'")?;
        Ok(())
    }).unwrap();
    drop(store);
    replace_preserving_metadata(
        &file,
        &lines(&[meta("a"), task(at(1), "turn_started", "legacy")]),
    );
    let store = Storage::open(&db).unwrap();
    assert_eq!(
        read(&store).activity,
        [(at(1).timestamp_millis(), i64::MAX)]
    );
}

#[test]
fn late_duplicate_proof_reopens_only_its_request_even_when_the_charge_is_unchanged() {
    use chrono::Duration;
    use std::fs;

    let first = at(0) - Duration::weeks(12);
    let end = first + Duration::seconds(2);
    let cut = at(0) - Duration::weeks(8);
    let span = [(first.timestamp_millis(), end.timestamp_millis())];
    let copy = |turn: &str, speed: &str, tokens| {
        let mut event = timed_sample(end, 20, tokens);
        event["payload"]["response_id"] = json!("stable-response");
        event["payload"]["turn_id"] = json!(turn);
        event["payload"]["service_tier"] = json!(speed);
        lines(&[
            meta("a"),
            task(first, "task_started", turn),
            event,
            task(end, "task_complete", turn),
        ])
    };
    for (turn, speed, tokens) in [
        ("other", "standard", 10),
        ("original", "fast", 10),
        ("original", "standard", 20),
    ] {
        for reverse in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("usage.db");
            let home = [dir.path().to_path_buf()];
            let sessions = dir.path().join("sessions");
            fs::create_dir_all(&sessions).unwrap();
            let read = |store: &Storage| {
                scan(store, &home, Some("scope"), Some("a"), Some(cut), at(59)).unwrap()
            };
            let clean = copy("original", "standard", 10);
            let opposing = copy(turn, speed, tokens);
            let (before, late) = if reverse {
                (&opposing, &clean)
            } else {
                (&clean, &opposing)
            };
            fs::write(sessions.join("first.jsonl"), before).unwrap();
            fs::write(sessions.join("identical.jsonl"), before).unwrap();
            fs::write(
                sessions.join("unrelated.jsonl"),
                lines(&[meta("a"), sample(1, 7)]),
            )
            .unwrap();
            let store = Storage::open(&db).unwrap();
            let (ordinary, valid, _) = read(&store);
            assert!(valid.complete && valid.conflicts.is_empty());
            assert_eq!(ordinary.len(), 2);
            seal_before(&store, cut);
            assert_eq!(read(&store).2, Some(cut));

            fs::write(sessions.join("late.jsonl"), late).unwrap();
            let (metered, disproved, replay) = read(&store);
            assert_eq!(replay, None);
            assert!(disproved.complete);
            assert_eq!(disproved.conflicts, span);
            assert_eq!(metered.len(), 2);
            assert_eq!(metered.iter().filter(|e| e.timestamp == end).count(), 1);
            if turn == "other" {
                assert_eq!(metered, ordinary);
            }
            // No journal commit yet. The cache must deliver the veto again
            // after a restart, despite unchanged charges and activity ranges.
            drop(store);
            let store = Storage::open(&db).unwrap();
            let (retained, recovered, replay) = read(&store);
            assert_eq!(replay, None);
            assert_eq!(retained, metered);
            assert_eq!(recovered.conflicts, span);
            seal_before(&store, cut);
            let (recent, suffix, replay) = read(&store);
            assert_eq!(replay, Some(cut));
            assert_eq!(recent.len(), 1);
            assert!(suffix.complete && suffix.conflicts.is_empty());
        }
    }
}

#[test]
fn a_read_gap_does_not_mask_an_independently_proven_duplicate_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let home = [dir.path().to_path_buf()];
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let store = Storage::open(&dir.path().join("usage.db")).unwrap();
    for (name, time) in [("one", at(1)), ("two", at(5))] {
        let mut event = timed_sample(time, 10, 25);
        event["payload"]["response_id"] = json!("same-response");
        std::fs::write(
            sessions.join(format!("{name}.jsonl")),
            lines(&[meta("a"), event]),
        )
        .unwrap();
    }
    std::fs::write(sessions.join("unreadable.jsonl"), [0xff]).unwrap();
    let (events, evidence, _) =
        scan(&store, &home, Some("scope"), Some("a"), None, at(59)).unwrap();
    assert_eq!(events.len(), 1);
    assert!(!evidence.complete);
    assert_eq!(
        evidence.conflicts,
        [at(1), at(5)].map(|t| (t.timestamp_millis(), t.timestamp_millis()))
    );
}

#[test]
fn trusted_receipt_mismatch_vetoes_the_retained_fact_without_rebilling_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let home = [dir.path().to_path_buf()];
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let old = at(0) - chrono::Duration::weeks(10);
    let cut = at(0) - chrono::Duration::weeks(6);
    let read =
        |store: &Storage| scan(store, &home, Some("scope"), Some("a"), Some(cut), at(59)).unwrap();
    std::fs::write(
        sessions.join("one.jsonl"),
        lines(&[meta("a"), timed_sample(old, 12, 10)]),
    )
    .unwrap();
    let store = Storage::open(&db).unwrap();
    let (mut events, clean, _) = read(&store);
    assert!(clean.complete && clean.conflicts.is_empty());
    seal_before(&store, cut);
    events[0].input = 50;
    events[0].total = 52;
    store
        .record_usage_events(PROVIDER, "scope", 1, &events, event_key)
        .unwrap();
    for _ in 0..2 {
        let store = Storage::open(&db).unwrap();
        let (retained, evidence, actual) = read(&store);
        assert_eq!(actual, None);
        assert_eq!(retained, events);
        assert_eq!(
            evidence.conflicts,
            [(old.timestamp_millis(), old.timestamp_millis())]
        );
    }
}

fn native_count(time: u32, bucket: &str, counters: Value) -> Value {
    let mut row = sample(time, 10);
    row["payload"]["model"] = json!("gpt-6-astra");
    row["payload"]["service_tier"] = json!("standard");
    row["payload"]["response_id"] = json!(format!("request-{time}"));
    row["payload"]["info"] = json!({bucket:counters});
    row
}

#[test]
fn native_counts_distinguish_missing_invalid_and_competing_aliases() {
    let parse = |usage| {
        parse_rollout(
            &lines(&[meta("a"), native_count(5, "last_token_usage", usage)]),
            Some("a"),
        )
        .0
        .remove(0)
    };
    let sparse = parse(json!({"output_tokens":10000}));
    assert!(sparse.usage_complete);
    assert_eq!(
        (sparse.input, sparse.output, sparse.total),
        (0, 10000, 10000)
    );
    let agreed = parse(json!({
        "input_tokens":100,"prompt_tokens":100,"input":100,
        "output_tokens":10,"completion_tokens":10,"output":10,
        "reasoning_output_tokens":4,"reasoning_tokens":4,
        "output_tokens_details":{"reasoning_tokens":4},
        "cached_input_tokens":5,"input_tokens_details":{"cached_tokens":5},
        "total_tokens":110,"totalTokens":110
    }));
    assert!(agreed.usage_complete);
    assert_eq!((agreed.input, agreed.output, agreed.total), (100, 10, 110));
    for field in [
        "input_tokens",
        "prompt_tokens",
        "input",
        "inputTokens",
        "promptTokens",
        "output_tokens",
        "completion_tokens",
        "output",
        "outputTokens",
        "completionTokens",
        "reasoning_output_tokens",
        "reasoning_tokens",
        "reasoningOutputTokens",
        "reasoningTokens",
        "cached_input_tokens",
        "cache_read_input_tokens",
        "cached_tokens",
        "cachedInputTokens",
        "cachedTokens",
        "cacheReadInputTokens",
        "total_tokens",
        "totalTokens",
    ] {
        for invalid in [
            json!("100"),
            Value::Null,
            json!(-1),
            json!(true),
            json!(1.5),
            json!([]),
            json!({}),
        ] {
            let mut counters = json!({"input_tokens":100,"output_tokens":10});
            counters[field] = invalid;
            let event = parse(counters);
            assert!(!event.usage_complete, "{field}");
            let known = match field {
                "input_tokens" => 10,
                "output_tokens" => 100,
                _ => 110,
            };
            assert_eq!(event.total, known, "{field}");
            assert!(event.cache_usage.is_none());
        }
    }
    for (usage, total) in [
        (
            json!({"input_tokens":"100000","output_tokens":10000}),
            10000,
        ),
        (
            json!({"input_tokens":"100000","output_tokens":10000,"totalTokens":110000}),
            110000,
        ),
        (
            json!({"input_tokens":100,"input":"bad","output_tokens":10}),
            110,
        ),
        (
            json!({"input_tokens":100,"input":101,"output_tokens":10}),
            10,
        ),
        (
            json!({"input":100,"output_tokens":10,"total_tokens":110,"totalTokens":119}),
            110,
        ),
        (
            json!({"input":100,"output":10,"reasoning_tokens":2,"reasoning_output_tokens":1}),
            110,
        ),
        (
            json!({"input":100,"output":10,"cached_tokens":1,"input_tokens_details":{"cached_tokens":2}}),
            110,
        ),
        (
            json!({"input":100,"output":10,"output_tokens_details":{"reasoning_tokens":null}}),
            110,
        ),
        (json!({"input_tokens":false}), 0),
    ] {
        let event = parse(usage);
        assert!(!event.usage_complete);
        assert_eq!(event.total, total);
    }
    for fields in [
        r#""input_tokens":100,"input_tokens":101"#,
        r#""input_tokens":"bad","input_tokens":100"#,
        r#""input_tokens":100,"input_tokens":"bad""#,
    ] {
        let row = native_count(
            5,
            "last_token_usage",
            json!({"input_tokens":100,"output_tokens":10}),
        );
        let journal = lines(&[meta("a"), row]).replace(r#""input_tokens":100"#, fields);
        let (events, _) = parse_rollout(&journal, Some("a"));
        assert!(!events[0].usage_complete);
        assert_eq!(events[0].output, 10);
    }
}

#[test]
fn malformed_cumulative_seed_never_becomes_zero_or_permanently_poisons_a_valid_delta() {
    let count = |time, counters| native_count(time, "total_token_usage", counters);
    let start = count(1, json!({"input_tokens":"bad","output_tokens":10}));
    let next = count(2, json!({"input_tokens":120,"output_tokens":15}));
    let final_row = count(3, json!({"input_tokens":160,"output_tokens":25}));
    let (events, evidence) = parse_rollout(&lines(&[meta("a"), start, next, final_row]), Some("a"));
    assert_eq!(
        events
            .iter()
            .map(|e| (e.input, e.output, e.total, e.usage_complete))
            .collect::<Vec<_>>(),
        [(0, 10, 10, false), (0, 5, 5, false), (40, 10, 50, true)]
    );
    assert_eq!(evidence.activity.len(), 3);
    let first = count(1, json!({"input":100,"output":10,"total_tokens":110}));
    let invalid = count(2, json!({"input":null,"output":10,"total_tokens":110}));
    let (events, evidence) = parse_rollout(
        &lines(&[
            meta("a"),
            first,
            invalid,
            count(3, json!({"input":130,"output":15,"total_tokens":145})),
            count(4, json!({"input":160,"output":20,"total_tokens":180})),
        ]),
        Some("a"),
    );
    assert_eq!(
        events
            .iter()
            .map(|e| (e.total, e.usage_complete))
            .collect::<Vec<_>>(),
        [(110, false), (35, false), (35, true)]
    );
    assert!(evidence
        .activity
        .contains(&(at(2).timestamp_millis(), at(2).timestamp_millis())));
}

#[test]
fn strong_receipt_upgrade_rejects_partial_prices_and_preserves_real_tokens_and_activity() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let home = [dir.path().to_path_buf()];
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let file = sessions.join("partial.jsonl");
    let invalid = native_count(
        5,
        "last_token_usage",
        json!({"input_tokens":"100000","output_tokens":10000}),
    );
    let absent = native_count(6, "last_token_usage", json!({"input_tokens":"bad"}));
    let normal = native_count(7, "last_token_usage", json!({"output_tokens":10000}));
    std::fs::write(&file, lines(&[meta("a"), invalid, absent, normal])).unwrap();
    let read = |store: &Storage| {
        let (mut events, evidence, _) =
            scan(store, &home, Some("scope"), Some("a"), None, at(59)).unwrap();
        events.sort_by_key(|e| e.timestamp);
        (events, evidence)
    };
    let store = Storage::open(&db).unwrap();
    let (mut previous, _) = read(&store);
    previous[0].usage_complete = true;
    store
        .record_usage_events(PROVIDER, "scope", 1, &previous[..1], event_key)
        .unwrap();
    store.codex_refresh(|db| {
        db.execute_batch("UPDATE log_file_cache SET events_json=json_set(events_json,'$.blocks_version',3) WHERE provider_id='codex';
            UPDATE codex_rollout_days SET payload=json_remove(payload,'$.unpriced')")?;
        Ok(())
    }).unwrap();
    drop(store);
    let store = Storage::open(&db).unwrap();
    let (events, evidence) = read(&store);
    assert_eq!(
        events
            .iter()
            .map(|e| (e.total, e.usage_complete))
            .collect::<Vec<_>>(),
        [(10000, false), (0, false), (10000, true)]
    );
    assert_eq!(
        evidence.activity,
        [5, 6, 7].map(|second| (at(second).timestamp_millis(), at(second).timestamp_millis()))
    );
    assert_eq!(read(&store).0, events);
    drop(store);
    std::fs::remove_file(file).unwrap();
    let store = Storage::open(&db).unwrap();
    assert_eq!(read(&store).0, events);
    assert_eq!(read(&store).1.activity, evidence.activity);
}

#[test]
fn simultaneous_invalid_and_legitimate_copies_do_not_depend_on_parse_order() {
    for reverse in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let home = [dir.path().to_path_buf()];
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let db = dir.path().join("usage.db");
        let good = lines(&[
            meta("a"),
            native_count(
                1,
                "last_token_usage",
                json!({"input_tokens":100000,"output_tokens":10000}),
            ),
        ]);
        let bad = lines(&[
            meta("a"),
            native_count(
                1,
                "last_token_usage",
                json!({"output_tokens":10000,"input":"bad"}),
            ),
        ]);
        let (first, second) = if reverse {
            (&bad, &good)
        } else {
            (&good, &bad)
        };
        std::fs::write(sessions.join("first.jsonl"), first).unwrap();
        std::fs::write(sessions.join("second.jsonl"), second).unwrap();
        let read = |store: &Storage| {
            scan(store, &home, Some("scope"), Some("a"), None, at(59))
                .unwrap()
                .0
        };
        for _ in 0..2 {
            let store = Storage::open(&db).unwrap();
            let events = read(&store);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].total, 110000);
            assert!(!events[0].usage_complete);
            assert_eq!(read(&store), events);
        }
        let store = Storage::open(&db).unwrap();
        let repaired = if reverse {
            "first.jsonl"
        } else {
            "second.jsonl"
        };
        std::fs::write(sessions.join(repaired), good).unwrap();
        let events = read(&store);
        assert_eq!(events.len(), 1);
        assert!(events[0].usage_complete);
    }
}

#[test]
fn malformed_last_on_an_unchanged_snapshot_withdraws_price_without_a_second_charge() {
    let usage = json!({"input_tokens":100,"output_tokens":10,"total_tokens":110});
    let first = native_count(1, "total_token_usage", usage.clone());
    let mut repeated = native_count(2, "total_token_usage", usage);
    repeated["payload"]["info"]["last_token_usage"] =
        json!({"input_tokens":"100","output_tokens":10});
    let next = native_count(
        3,
        "total_token_usage",
        json!({"input_tokens":120,"output_tokens":15,"total_tokens":135}),
    );
    let (events, evidence) = parse_rollout(&lines(&[meta("a"), first, repeated, next]), Some("a"));
    assert_eq!(
        events
            .iter()
            .map(|e| (e.total, e.usage_complete))
            .collect::<Vec<_>>(),
        [(110, false), (25, true)]
    );
    assert!(evidence
        .activity
        .contains(&(at(2).timestamp_millis(), at(2).timestamp_millis())));
    assert!(evidence
        .conflicts
        .contains(&(at(2).timestamp_millis(), at(2).timestamp_millis())));
}

#[test]
fn structural_counter_errors_and_split_ttl_evidence_are_not_valid_baselines() {
    for broken in [Value::Null, json!({}), json!("bad")] {
        let rows = [
            meta("a"),
            native_count(1, "total_token_usage", broken),
            native_count(2, "total_token_usage", json!({"input":100,"output":10})),
            native_count(3, "total_token_usage", json!({"input":120,"output":15})),
        ];
        let (events, _) = parse_rollout(&lines(&rows), Some("a"));
        assert_eq!(
            events
                .iter()
                .map(|e| (e.total, e.usage_complete))
                .collect::<Vec<_>>(),
            [(0, false), (0, false), (25, true)]
        );
    }
    let mut usage = json!({"input":100,"input_tokens_details":{
        "cached_tokens":10, "cache_write_tokens":30,
        "cache_write_tokens_details":{"ttl_30m_tokens":10,"ttl_12h_tokens":20}
    }});
    let read = |usage| {
        parse_rollout(
            &lines(&[meta("a"), native_count(5, "last_token_usage", usage)]),
            Some("a"),
        )
        .0
        .remove(0)
    };
    let control = read(usage.clone());
    assert!(control.usage_complete);
    assert_eq!(
        (
            control.cached,
            control.cache_write_30m,
            control.cache_write_12h
        ),
        (10, 10, 20)
    );
    usage["input_tokens_details"]["cache_write_tokens_details"]
        .as_object_mut()
        .unwrap()
        .remove("ttl_12h_tokens");
    usage["input_tokens_details"]["cacheWriteTokensDetails"] = json!({"ttl12hTokens":20});
    assert!(!read(usage).usage_complete);
}

fn mixed_count(second: u32, last: Option<u64>, total: Option<u64>) -> Value {
    let mut row = sample(second, 10);
    row["payload"]["model"] = json!("gpt-6-astra");
    row["payload"]["service_tier"] = json!("standard");
    let mut info = json!({});
    if let Some(last) = last {
        info["last_token_usage"] = json!({"output_tokens":last});
    }
    if let Some(total) = total {
        info["total_token_usage"] = json!({"output_tokens":total});
    }
    row["payload"]["info"] = info;
    row
}

#[test]
fn cumulative_cursor_counts_each_paid_increment_once_across_format_switches() {
    let last = |t| mixed_count(t, Some(10000), None);
    let total = |t, n| mixed_count(t, None, Some(n));
    for rows in [
        vec![total(3, 10000), last(5), total(7, 30000)],
        vec![last(3), last(5), total(7, 30000)],
        vec![last(3), total(4, 10000), last(5), total(7, 30000)],
        vec![
            last(3),
            mixed_count(5, Some(10000), Some(20000)),
            total(7, 30000),
        ],
        vec![total(3, 10000), last(5), total(6, 20000), total(7, 30000)],
        vec![
            total(3, 10000),
            mixed_count(4, Some(0), None),
            last(5),
            total(7, 30000),
        ],
    ] {
        let mut journal = vec![meta("a")];
        journal.extend(rows);
        let (events, evidence) = parse_rollout(&lines(&journal), Some("a"));
        assert!(evidence.complete && evidence.conflicts.is_empty());
        assert_eq!(
            events
                .iter()
                .map(|event| (
                    event.timestamp,
                    event.output,
                    event.total,
                    event.usage_complete
                ))
                .collect::<Vec<_>>(),
            [3, 5, 7].map(|t| (at(t), 10000, 10000, true))
        );
    }
}

#[test]
fn reasoning_display_convention_neither_moves_the_cursor_nor_repeats_the_last_charge() {
    for first_reports in [true, false] {
        let first = json!({"input_tokens":100000,"output_tokens":10000,"reasoning_output_tokens":5000,"total_tokens":110000});
        let mut repeated = Vec::new();
        for (second, reported) in [(1, first_reports), (2, !first_reports)] {
            let mut row = mixed_count(second, None, None);
            let mut cumulative = first.clone();
            if !reported {
                cumulative.as_object_mut().unwrap().remove("total_tokens");
            }
            row["payload"]["info"] =
                json!({"last_token_usage":first,"total_token_usage":cumulative});
            repeated.push(row);
        }
        let mut later = mixed_count(4, None, None);
        later["payload"]["info"]["total_token_usage"] = json!({"input_tokens":120000,"output_tokens":15000,"reasoning_output_tokens":6500,"total_tokens":135000});
        let mut middle = mixed_count(3, None, None);
        middle["payload"]["info"]["last_token_usage"] =
            json!({"input_tokens":10000,"output_tokens":1000,"reasoning_output_tokens":500});
        let (events, evidence) = parse_rollout(
            &lines(&[
                meta("a"),
                repeated.remove(0),
                repeated.remove(0),
                middle,
                later,
            ]),
            Some("a"),
        );
        assert!(evidence.complete && evidence.conflicts.is_empty());
        assert_eq!(
            events
                .iter()
                .map(|e| (e.input, e.output, e.reasoning, e.total, e.usage_complete))
                .collect::<Vec<_>>(),
            [
                (100000, 10000, 5000, 110000, true),
                (10000, 1000, 500, 11500, true),
                (10000, 4000, 1000, 14000, true)
            ]
        );
        assert_eq!(evidence.points.len(), 4);
    }
}

#[test]
fn counter_regression_and_unobservable_middle_cannot_create_a_second_charge() {
    for lost in [mixed_count(2, None, Some(100)), mixed_count(2, None, None)] {
        let (events, evidence) = parse_rollout(
            &lines(&[
                meta("a"),
                mixed_count(1, None, Some(10000)),
                lost,
                mixed_count(3, None, Some(11000)),
                mixed_count(4, None, Some(11500)),
            ]),
            Some("a"),
        );
        assert!(!evidence.complete);
        assert_eq!(
            events
                .iter()
                .map(|e| (e.total, e.usage_complete))
                .collect::<Vec<_>>(),
            [(10000, true), (1000, false), (500, true)]
        );
    }
    let (events, _) = parse_rollout(
        &lines(&[
            meta("a"),
            mixed_count(1, None, Some(10000)),
            mixed_count(2, Some(2000), Some(15000)),
            mixed_count(3, None, Some(16000)),
        ]),
        Some("a"),
    );
    assert_eq!(
        events
            .iter()
            .map(|e| (e.total, e.usage_complete))
            .collect::<Vec<_>>(),
        [(10000, true), (2000, false), (1000, true)]
    );
}

#[test]
fn session_switch_and_replayed_last_use_separate_usage_cursors() {
    let mut other = meta("a");
    other["payload"]["id"] = json!("second");
    let (events, evidence) = parse_rollout(
        &lines(&[
            meta("a"),
            mixed_count(1, Some(100), None),
            other,
            mixed_count(1, None, Some(120)),
            meta("a"),
            mixed_count(2, None, Some(150)),
        ]),
        Some("a"),
    );
    assert!(evidence.complete && evidence.conflicts.is_empty());
    assert_eq!(
        events.iter().map(|e| e.total).collect::<Vec<_>>(),
        [100, 120, 50]
    );
    assert_ne!(events[0].source_id, events[1].source_id);
    let mut child = meta("a");
    child["payload"]["parent_thread_id"] = json!("parent");
    let (events, _) = parse_rollout(
        &lines(&[
            child,
            mixed_count(1, None, Some(100)),
            mixed_count(2, Some(30), None),
            json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"live"}}),
            task(at(3), "task_started", "child-turn"),
            mixed_count(4, None, Some(150)),
        ]),
        Some("a"),
    );
    assert_eq!(events.len(), 1);
    assert_eq!((events[0].output, events[0].total), (20, 20));
}

#[test]
fn upgraded_receipt_supersedes_inflated_mixed_delta_and_redundant_historical_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("usage.db");
    let home = [dir.path().to_path_buf()];
    let path = dir.path().join("sessions/mixed.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let rows = [
        meta("a"),
        mixed_count(1, None, Some(10)),
        mixed_count(2, Some(10), None),
        mixed_count(3, None, Some(20)),
        mixed_count(4, Some(10), None),
        mixed_count(5, None, Some(40)),
    ];
    std::fs::write(&path, lines(&rows)).unwrap();
    let read = |store: &Storage| {
        let (events, evidence, _) =
            scan(store, &home, Some("scope"), Some("a"), None, at(59)).unwrap();
        assert!(evidence.complete && evidence.conflicts.is_empty());
        assert_eq!(events.len(), 4);
        assert!(events.iter().all(|e| e.total == 10 && e.usage_complete));
        events
    };
    let store = Storage::open(&db).unwrap();
    let correct = read(&store);
    let (stale, _) = parse_rollout(
        &lines(&[
            meta("a"),
            mixed_count(3, Some(10), None),
            mixed_count(5, Some(20), None),
        ]),
        Some("a"),
    );
    store
        .record_usage_events(PROVIDER, "scope", 1, &stale, event_key)
        .unwrap();
    store.codex_refresh(|db| {
        db.execute_batch("UPDATE log_file_cache SET events_json=json_set(events_json,'$.blocks_version',4) WHERE provider_id='codex';
            UPDATE codex_rollout_days SET payload=json_remove(payload,'$.replays');")?;
        Ok(())
    }).unwrap();
    drop(store);
    let store = Storage::open(&db).unwrap();
    assert_eq!(read(&store), correct);
    assert_eq!(read(&store), correct);
    drop(store);
    std::fs::remove_file(path).unwrap();
    let store = Storage::open(&db).unwrap();
    let (retained, lost, _) = scan(&store, &home, Some("scope"), Some("a"), None, at(59)).unwrap();
    assert!(!lost.complete && lost.conflicts.is_empty());
    assert_eq!(retained, correct);
    assert_eq!(read(&store), correct);
}

#[test]
fn paired_stale_absolute_cannot_rebill_the_previous_or_following_request() {
    let (events, evidence) = parse_rollout(
        &lines(&[
            meta("a"),
            mixed_count(1, None, Some(100)),
            mixed_count(2, Some(50), None),
            mixed_count(3, Some(50), Some(100)),
            mixed_count(4, None, Some(180)),
        ]),
        Some("a"),
    );
    assert!(!evidence.complete);
    assert_eq!(
        events.iter().map(|e| e.output).collect::<Vec<_>>(),
        [100, 50, 30]
    );
    assert!(!events[2].usage_complete);
    let (events, _) = parse_rollout(
        &lines(&[
            meta("a"),
            mixed_count(1, None, Some(100)),
            mixed_count(2, Some(50), Some(120)),
            mixed_count(3, None, Some(180)),
            mixed_count(4, None, Some(200)),
        ]),
        Some("a"),
    );
    assert_eq!(
        events
            .iter()
            .map(|e| (e.output, e.usage_complete))
            .collect::<Vec<_>>(),
        [(100, true), (50, false), (30, false), (20, true)]
    );
}

fn paired(second: u32, total: Value, last: Value) -> Value {
    let mut row = sample(second, second);
    row["payload"]["model"] = json!("gpt-6-astra");
    row["payload"]["info"] = json!({"total_token_usage":total,"last_token_usage":last});
    row
}

fn counters(input: u64, cached: u64, output: u64, reasoning: u64) -> Value {
    json!({"input_tokens":input,"cached_input_tokens":cached,"cache_write_input_tokens":0,
        "output_tokens":output,"reasoning_output_tokens":reasoning,"total_tokens":input+output})
}

fn compaction() -> Vec<Value> {
    let base = counters(100, 80, 10, 4);
    let mut placeholder = counters(0, 0, 0, 0);
    placeholder["total_tokens"] = json!(40906);
    let mut next = sample(4, 4);
    next["payload"]["info"]["total_token_usage"] = counters(140, 85, 13, 5);
    vec![
        meta("a"),
        paired(1, base.clone(), base.clone()),
        json!({"type":"compacted","payload":{"replacement_history":[]}}),
        json!({"type":"world_state","payload":{}}),
        json!({"type":"turn_context","payload":{"model":"gpt-6-astra"}}),
        json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"live"}}),
        paired(3, base, placeholder),
        next,
    ]
}

#[test]
fn context_size_preserves_the_paid_claim_quota_and_following_delta() {
    let (events, proof, claims) = parse_rollout_with_proof(&lines(&compaction()), Some("a"));
    assert!(proof.complete && proof.conflicts.is_empty());
    assert_eq!(
        proof.points.iter().map(|p| p.percent).collect::<Vec<_>>(),
        [1., 3., 4.]
    );
    assert_eq!(proof.activity.len(), 2);
    assert_eq!(
        events
            .iter()
            .map(|e| (e.total, e.cache_usage))
            .collect::<Vec<_>>(),
        [(110, Some((80, 100))), (43, Some((5, 40)))]
    );
    assert_eq!(claims.records.len(), 2);
    for (claim, event) in claims.records.iter().zip(&events) {
        assert!(event.usage_complete);
        assert_eq!(claim.proof.digest, usage_event_key(event).unwrap());
        assert_eq!(claim.proof.complete_total, Some(event.total));
    }
}

#[test]
fn only_exact_context_snapshots_can_follow_a_real_marker() {
    for case in 0..10 {
        let mut rows = compaction();
        let last = &mut rows[6]["payload"]["info"]["last_token_usage"];
        match case {
            0 => last["cached_input_tokens"] = json!(1),
            1 => last["reasoning_output_tokens"] = json!("0"),
            2 => last["cache_write_input_tokens"] = json!(1),
            3 => last["prompt_tokens"] = json!(1),
            4 => {
                last.as_object_mut().unwrap().remove("output_tokens");
            }
            5 => rows[6]["payload"]["info"]["total_token_usage"]["cached_input_tokens"] = json!(79),
            6 => rows[2] = json!({"type":"other","payload":{"type":"compacted"}}),
            7 => rows[5] = task(at(2), "task_started", "new"),
            8 => {
                let mut changed = rows[6].clone();
                changed["payload"]["info"]["last_token_usage"]["total_tokens"] = json!(40907);
                rows.insert(7, changed);
            }
            _ => {
                rows[6]["payload"]["info"]["total_token_usage"]["cache_write_input_tokens"] =
                    json!(1)
            }
        }
        let (events, proof, claims) = parse_rollout_with_proof(&lines(&rows), Some("a"));
        assert_eq!(events.len(), 2, "case {case}");
        assert!(
            !events[0].usage_complete && events[0].cache_usage.is_none(),
            "case {case}"
        );
        assert_eq!(claims.records[0].proof.complete_total, None);
        assert!(!proof.conflicts.is_empty());
        assert_eq!(events[1].total, 43);
    }
}

#[test]
fn verified_context_can_repeat_with_new_quota_but_not_across_turns_or_responses() {
    for case in 0..3 {
        let mut rows = compaction();
        let mut repeat = rows[6].clone();
        repeat["timestamp"] = json!(at(4));
        repeat["payload"]["rate_limits"]["secondary"]["used_percent"] = json!(23);
        if case == 2 {
            repeat["payload"]["response_id"] = json!("another");
        }
        rows[7]["timestamp"] = json!(at(5));
        rows.insert(
            7,
            if case == 1 {
                task(at(3), "task_started", "new")
            } else {
                json!({"type":"event_msg","payload":{"type":"item_completed"}})
            },
        );
        rows.insert(8, repeat);
        let (events, proof) = parse_rollout(&lines(&rows), Some("a"));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].usage_complete, case == 0);
        assert_eq!(events[0].cache_usage.is_some(), case == 0);
        assert_eq!(proof.conflicts.is_empty(), case == 0);
        assert_eq!(proof.points[2].percent, 23.);
        assert_eq!(events[1].cache_usage, Some((5, 40)));
    }
}

#[test]
fn anonymous_placeholder_replay_respects_intervening_turn_evidence() {
    for (kind, turn, accepted) in [
        ("turn_context", "a", true),
        ("turn_context", "b", false),
        ("item_completed", "a", true),
        ("item_completed", "b", false),
        ("response_item", "b", false),
    ] {
        let mut rows = compaction();
        rows[4]["payload"]["turn_id"] = json!("a");
        let mut repeat = rows[6].clone();
        repeat["timestamp"] = json!(at(4));
        repeat["payload"]["rate_limits"]["secondary"]["used_percent"] = json!(23);
        rows[7]["timestamp"] = json!(at(5));
        let boundary = if kind == "item_completed" {
            task(at(3), kind, turn)
        } else {
            json!({"type":kind,"payload":{"turn_id":turn}})
        };
        rows.insert(7, boundary);
        rows.insert(
            8,
            json!({"type":"event_msg","payload":{"type":"item_completed"}}),
        );
        rows.insert(9, repeat);
        let (events, proof, claims) = parse_rollout_with_proof(&lines(&rows), Some("a"));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].usage_complete, accepted);
        assert_eq!(events[0].cache_usage.is_some(), accepted);
        assert_eq!(
            claims.records[0].proof.complete_total,
            accepted.then_some(110)
        );
        assert_eq!(proof.conflicts.is_empty(), accepted);
        assert_eq!(proof.points[2].percent, 23.);
        assert_eq!(events[1].cache_usage, Some((5, 40)));
    }
}

#[test]
fn first_placeholder_can_bind_the_turn_when_the_context_does_not() {
    for first_path in ["/turn_id", "/payload/turn_id"] {
        for repeat_path in ["/turn_id", "/payload/turn_id"] {
            for (repeat_turn, accepted) in [("a", true), ("b", false)] {
                let mut rows = compaction();
                let mut repeat = rows[6].clone();
                let bind = |row: &mut Value, path: &str, turn: &str| {
                    if path == "/turn_id" {
                        row["turn_id"] = json!(turn);
                    } else {
                        row["payload"]["turn_id"] = json!(turn);
                    }
                };
                bind(&mut rows[6], first_path, "a");
                bind(&mut repeat, repeat_path, repeat_turn);
                repeat["timestamp"] = json!(at(4));
                repeat["payload"]["rate_limits"]["secondary"]["used_percent"] = json!(23);
                rows[7]["timestamp"] = json!(at(5));
                rows.insert(
                    7,
                    json!({"type":"event_msg","payload":{"type":"item_completed"}}),
                );
                rows.insert(8, repeat);
                let (events, proof, claims) = parse_rollout_with_proof(&lines(&rows), Some("a"));
                assert_eq!(events.len(), 2);
                assert_eq!(events[0].usage_complete, accepted);
                assert_eq!(events[0].cache_usage, accepted.then_some((80, 100)));
                assert_eq!(
                    claims.records[0].proof.complete_total,
                    accepted.then_some(110)
                );
                assert_eq!(proof.conflicts.is_empty(), accepted);
                assert_eq!(proof.points[2].percent, 23.);
                assert_eq!(events[1].cache_usage, Some((5, 40)));
            }
        }
    }
    for prior in [4, 6] {
        let mut rows = compaction();
        rows[prior]["turn_id"] = json!("b");
        rows[6]["payload"]["turn_id"] = json!("a");
        let (events, proof) = parse_rollout(&lines(&rows), Some("a"));
        assert!(!events[0].usage_complete && events[0].cache_usage.is_none());
        assert!(!proof.conflicts.is_empty());
    }
}

fn fork_rows() -> Vec<Value> {
    vec![
        json!({"type":"session_meta","ordinal":9319,"payload":{"id":"live","account_id":"a",
            "forked_from_id":"parent","forked_from_ordinal_exclusive":9319}}),
        json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"live"}}),
        task(at(1), "task_started", "child"),
        paired(2, counters(1000, 800, 100, 50), counters(120, 70, 10, 4)),
        paired(3, counters(1040, 805, 103, 51), counters(40, 5, 3, 1)),
    ]
}

#[test]
fn only_a_live_unseeded_fork_may_inherit_a_consistent_parent_balance() {
    for copied in [false, true] {
        let mut rows = fork_rows();
        if copied {
            let parent = counters(880, 730, 90, 46);
            rows.insert(1, paired(0, parent.clone(), parent));
        }
        let (events, proof) = parse_rollout(&lines(&rows), Some("a"));
        assert!(proof.complete && proof.conflicts.is_empty());
        assert_eq!(
            events
                .iter()
                .map(|e| (e.total, e.cache_usage))
                .collect::<Vec<_>>(),
            [(130, Some((70, 120))), (43, Some((5, 40)))]
        );
        assert_eq!(proof.points.len(), 2);
        assert!(parse_rollout(&lines(&rows), Some("foreign")).0.is_empty());
    }
    let mut rows = fork_rows();
    rows.remove(2);
    assert!(parse_rollout(&lines(&rows), Some("a")).0.is_empty());
    let mut rows = fork_rows();
    rows[3]["payload"]["info"]
        .as_object_mut()
        .unwrap()
        .remove("last_token_usage");
    let (events, proof) = parse_rollout(&lines(&rows), Some("a"));
    assert!(!proof.complete);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].cache_usage, Some((5, 40)));
}

#[test]
fn fork_last_only_prefix_never_turns_the_parent_balance_into_a_child_delta() {
    for paired_absolute in [false, true] {
        let mut rows = fork_rows();
        rows[3]["payload"]["info"]
            .as_object_mut()
            .unwrap()
            .remove("total_token_usage");
        if !paired_absolute {
            rows[4]["payload"]["info"]
                .as_object_mut()
                .unwrap()
                .remove("last_token_usage");
        }
        let mut next = sample(4, 4);
        next["payload"]["info"]["total_token_usage"] = counters(1060, 810, 104, 51);
        rows.push(next);
        let (events, proof, claims) = parse_rollout_with_proof(&lines(&rows), Some("a"));
        assert_eq!(proof.complete, paired_absolute);
        assert_eq!(claims.replays.len(), usize::from(!paired_absolute));
        assert_eq!(
            events.iter().map(|e| e.total).collect::<Vec<_>>(),
            if paired_absolute {
                vec![130, 43, 21]
            } else {
                vec![130, 21]
            }
        );
        assert_eq!(events.last().unwrap().cache_usage, Some((5, 20)));
        assert!(events.iter().all(|e| e.usage_complete));
    }
    // A balance that covers the final request in isolation, but cannot
    // also contain the child prefix, cannot be treated as a valid parent.
    let mut rows = fork_rows();
    rows[3]["payload"]["info"]
        .as_object_mut()
        .unwrap()
        .remove("total_token_usage");
    rows[4]["payload"]["info"]["total_token_usage"] = counters(170, 100, 20, 6);
    let (events, _) = parse_rollout(&lines(&rows), Some("a"));
    assert!(!events[1].usage_complete && events[1].cache_usage.is_none());
}

#[test]
fn fork_exception_cannot_mask_contradictory_totals_or_a_second_mismatch() {
    for case in 0..11 {
        let mut rows = fork_rows();
        match case {
            0 => rows[3]["payload"]["info"]["last_token_usage"] = counters(1001, 800, 10, 4),
            1 => rows[3]["payload"]["info"]["last_token_usage"] = counters(900, 50, 10, 4),
            2 => rows[3]["payload"]["info"]["last_token_usage"] = counters(120, 70, 90, 4),
            3 => rows[3]["payload"]["info"]["total_token_usage"]["total_tokens"] = json!(1099),
            4 => rows[0] = meta("a"),
            5 => rows[0]["payload"]["forked_from_id"] = json!(false),
            6 => {
                let parent = counters(850, 700, 90, 46);
                rows.insert(1, paired(0, parent.clone(), parent));
            }
            7 => rows[4]["payload"]["info"]["last_token_usage"] = counters(30, 5, 3, 1),
            8 => {
                rows[3]["payload"]["info"]["last_token_usage"]["cache_write_input_tokens"] =
                    json!(1000)
            }
            9 => {
                rows[3]["payload"]["info"]["total_token_usage"]["cache_write_input_tokens"] =
                    json!(1)
            }
            _ => rows[3]["payload"]["info"]["last_token_usage"]["cacheWriteInputTokens"] = json!(1),
        }
        let (events, _) = parse_rollout(&lines(&rows), Some("a"));
        let disputed = &events[usize::from(case == 7)];
        assert!(
            !disputed.usage_complete && disputed.cache_usage.is_none(),
            "case {case}"
        );
    }
}

fn packed(text: &str) -> Vec<u8> {
    zstd::stream::encode_all(text.as_bytes(), 1).unwrap()
}

#[test]
fn upgrade_repairs_unchanged_live_and_both_disappeared_archive_names_once() {
    use std::fs;
    for archived in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let home = [dir.path().to_owned()];
        let db = dir.path().join("usage.db");
        let store = Storage::open(&db).unwrap();
        let name = "rollout-2026-07-10T08-00-00-live.jsonl";
        let active = dir.path().join("sessions/2026/07/10").join(name);
        let flat = dir.path().join("archived_sessions").join(name);
        fs::create_dir_all(active.parent().unwrap()).unwrap();
        fs::create_dir_all(flat.parent().unwrap()).unwrap();
        let raw = lines(&compaction());
        let read =
            |store: &Storage| scan(store, &home, Some("scope"), Some("a"), None, at(59)).unwrap();
        // The old parser treated the marker like any other unrelated row.
        let old = raw.replace("compacted", "unrelated");
        fs::write(&active, &old).unwrap();
        if archived {
            fs::write(&flat, &old).unwrap();
        }
        let prior = read(&store).0;
        assert!(prior.iter().any(|e| !e.usage_complete));
        if archived {
            fs::remove_file(&active).unwrap();
            fs::remove_file(&flat).unwrap();
            fs::write(flat.with_extension("jsonl.zst"), packed(&raw)).unwrap();
        } else {
            fs::write(&active, &raw).unwrap();
            let file = File::open(&active).unwrap();
            let revision = Revision::read(&file).unwrap();
            let stamp = crate::hashing::sha256_hex(&revision.stamp.unwrap());
            store.codex_refresh(|db| {
                db.execute("UPDATE log_file_cache SET modified_nanos=?1,events_json=json_set(events_json,'$.file_proof',?2)",
                    rusqlite::params![revision.metadata.modified_nanos,stamp])?;
                Ok(())
            }).unwrap();
        }
        store.codex_refresh(|db| {
            db.execute_batch("UPDATE log_file_cache SET events_json=json_set(events_json,'$.blocks_version',6);
                UPDATE log_file_cache SET events_json=json_set(events_json,'$.blocks_version',5,'$.complete',json('false')) WHERE path LIKE '%2026%07%10%rollout%';
                UPDATE codex_rollout_days SET payload=json_remove(json_set(payload,'$.points',json('[]')),'$.claims','$.conflicts') WHERE path LIKE '%2026%07%10%rollout%';")?;
            Ok(())
        }).unwrap();
        drop(store);
        let correct = parse_rollout(&raw, Some("a")).0;
        for _ in 0..2 {
            let store = Storage::open(&db).unwrap();
            let (mut restored, proof, _) = read(&store);
            restored.sort_by_key(|e| e.timestamp);
            assert_eq!(restored, correct);
            assert!(proof.conflicts.is_empty());
            assert_eq!(read(&store).0.len(), 2);
            assert!(scan(&store, &home, Some("other"), Some("b"), None, at(59))
                .unwrap()
                .0
                .is_empty());
        }
    }
}

#[test]
fn archived_unbound_turns_veto_their_history_without_freezing_later_scans() {
    use chrono::Duration;
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let home = [dir.path().to_owned()];
    let db = dir.path().join("usage.db");
    let file = dir.path().join("archived_sessions/old.jsonl.zst");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let unknown = json!({"type":"session_meta","payload":{"id":"legacy"}});
    let mut start = task(at(3), "task_started", "old");
    start["payload"]["started_at"] = json!(at(1).timestamp());
    let mut rate = sample(9, 30);
    rate["payload"]["info"] = Value::Null;
    fs::write(
        &file,
        packed(&lines(&[unknown, start, sample(4, 20), rate])),
    )
    .unwrap();
    let read =
        |store: &Storage, cut, now| scan(store, &home, Some("scope"), Some("a"), cut, now).unwrap();
    let store = Storage::open(&db).unwrap();
    let (paid, recent, _) = read(&store, None, at(10));
    assert!(!recent.complete && recent.points.is_empty() && recent.links.is_empty());
    assert_eq!(paid.len(), 1);
    let last = at(9) + Duration::milliseconds(STALE_OPEN_MS);
    let guard_end = last + Duration::milliseconds(GUARD_MS);
    let boundary = guard_end + Duration::weeks(1);
    assert!(!read(&store, None, boundary).1.complete);
    drop(store);

    let store = Storage::open(&db).unwrap();
    let now = boundary + Duration::weeks(8);
    let (retained, old, _) = read(&store, None, now);
    assert_eq!(retained, paid);
    assert!(old.complete && old.points.is_empty() && old.links.is_empty());
    assert!(old
        .conflicts
        .contains(&(at(1).timestamp_millis(), last.timestamp_millis())));
    assert!(old.activity.contains(&(at(1).timestamp_millis(), i64::MAX)));
    seal_before(&store, guard_end);
    assert!(!read(&store, Some(guard_end), now).1.complete);
    let later = guard_end + Duration::days(1);
    seal_before(&store, later);
    let (_, refreshed, _) = read(&store, Some(later), now);
    assert!(refreshed.complete && refreshed.points.is_empty());
    let (suffix, rolling, actual) = read(&store, Some(later), now);
    assert_eq!(actual, Some(later));
    assert!(suffix.is_empty() && rolling.complete && rolling.conflicts.is_empty());
}

#[test]
fn archive_age_cannot_hide_an_unbounded_read_or_new_unowned_rows() {
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let home = [dir.path().to_owned()];
    let store = Storage::open(&dir.path().join("usage.db")).unwrap();
    let file = dir.path().join("archived_sessions/old.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let now = at(0) + chrono::Duration::days(90);
    let read = || scan(&store, &home, Some("scope"), Some("a"), None, now).unwrap();
    let old = lines(&[
        json!({"type":"session_meta","payload":{"id":"legacy"}}),
        sample(1, 10),
    ]);
    fs::write(&file, &old).unwrap();
    let (events, history, _) = read();
    assert!(history.complete && history.points.is_empty());
    let mut recent = timed_sample(now, 40, 8);
    recent["payload"]["info"] = Value::Null;
    let mut ambiguous = recent.clone();
    ambiguous["timestamp"] = json!("2026-07-10T08:00:10");
    for row in [
        "{".to_owned(),
        ambiguous.to_string(),
        recent.to_string(),
        lines(&[meta("b"), sample(2, 10)]),
    ] {
        fs::write(&file, format!("{old}\n{row}")).unwrap();
        let (kept, proof, _) = read();
        assert!(!proof.complete && proof.points.is_empty());
        assert_eq!(kept, events);
    }
}

#[test]
fn compressed_sources_require_a_complete_stream_and_preserve_independent_vetoes() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let home = [dir.path().to_owned()];
    let db = dir.path().join("usage.db");
    let store = Storage::open(&db).unwrap();
    let active = dir.path().join("sessions/child.jsonl.zst");
    let flat = dir.path().join("archived_sessions/other.jsonl.zst");
    fs::create_dir_all(active.parent().unwrap()).unwrap();
    fs::create_dir_all(flat.parent().unwrap()).unwrap();
    let child = lines(&fork_rows());
    let mut broken = packed(&child);
    broken.pop();
    fs::write(&active, broken).unwrap();
    fs::write(active.with_extension("zst.tmp"), packed(&child)).unwrap();
    let read = || scan(&store, &home, Some("scope"), Some("a"), None, at(59)).unwrap();
    let (events, proof, _) = read();
    assert!(events.is_empty() && !proof.complete);
    fs::write(&active, packed(&child)).unwrap();
    fs::write(&flat, packed(&child)).unwrap();
    fs::write(active.with_extension(""), &child).unwrap();
    let (events, proof, _) = read();
    assert!(proof.complete && proof.conflicts.is_empty());
    assert_eq!(events.iter().map(|e| e.total).sum::<u64>(), 173);
    assert!(events.iter().all(|e| e.cache_usage.is_some()));
    fs::write(
        &flat,
        packed(&child.replace("forked_from_id", "parent_thread_id")),
    )
    .unwrap();
    let (events, proof, _) = read();
    assert_eq!(events.len(), 2);
    assert!(!proof.conflicts.is_empty());
    assert!(events
        .iter()
        .any(|e| e.timestamp == at(2) && !e.usage_complete && e.cache_usage.is_none()));
    fs::write(&flat, b"bad archive").unwrap();
    let (events, proof, _) = read();
    assert!(!proof.complete && events.iter().any(|e| !e.usage_complete));
}
