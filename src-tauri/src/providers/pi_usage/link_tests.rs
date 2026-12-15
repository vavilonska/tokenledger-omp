use std::{fs, path::Path};

use serde_json::{json, Value};
use tempfile::tempdir;

use super::{log_usage, retain_codex_in, Evidence, Storage};

const START: i64 = 1_783_864_800_234;
const END: i64 = START + 1200;

fn turn(session: &str, user: &str) -> [Value; 3] {
    [
        json!({"type":"session", "id":session}),
        json!({"type":"message", "id":user, "timestamp":START,
            "message":{"role":"user", "provider":"openai-codex"}}),
        json!({"type":"message", "id":"answer", "parentId":user, "timestamp":END,
            "message":{"role":"assistant", "provider":"openai-codex", "model":"unpriced",
                "usage":{"input":7}}}),
    ]
}

fn write(path: &Path, rows: &[Value]) {
    let content = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(path, content).unwrap();
}

fn scan(db: &Storage, root: &Path) -> Evidence {
    retain_codex_in(db, root, Some("account"), None)
        .unwrap()
        .evidence
}

#[test]
fn same_millisecond_in_another_file_requires_both_session_and_user_to_match() {
    for (session, user, same_request) in [
        ("session-b", "user-a", false),
        ("session-a", "user-b", false),
        ("session-a", "user-a", true),
    ] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let database = root.join("usage.db");
        let db = Storage::open(&database).unwrap();
        let x = root.join("x.jsonl");
        let y = root.join("y.jsonl");
        write(&x, &turn("session-a", "user-a")[..2]);
        let pending = scan(&db, root);
        assert!(pending.complete);
        assert_eq!(pending.activity, [(START, i64::MAX)]);
        assert_eq!(pending.links.len(), 1);
        let (a, b, key) = &pending.links[0];
        assert_eq!((*a, *b), (START, i64::MAX));
        assert!(key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()));
        fs::remove_file(x).unwrap();
        write(&y, &turn(session, user));
        let closed = scan(&db, root);
        assert!(closed.complete);
        assert_eq!(closed.activity, [(START, END)]);
        assert_eq!(closed.links.len(), 1);
        let (a, b, closed_key) = &closed.links[0];
        assert_eq!((*a, *b), (START, END));
        assert_eq!(key == closed_key, same_request);
        let ledger = db.load_usage_events::<Value>("pi", "account", 1).unwrap();
        let serialized = serde_json::to_string(&ledger).unwrap();
        assert!(!serialized.contains(session) && !serialized.contains(user));
        db.codex_refresh(|tx| {
            tx.execute_batch("CREATE TRIGGER no_pi_reparse BEFORE INSERT ON local_usage_events
                WHEN NEW.provider_id='pi' BEGIN SELECT RAISE(ABORT,'unexpected journal write'); END;")?;
            Ok(())
        }).unwrap();
        drop(db);
        let db = Storage::open(&database).unwrap();
        assert_eq!(scan(&db, root).links, closed.links);
        fs::remove_file(y).unwrap();
        assert_eq!(scan(&db, root).links, closed.links);
    }
}

#[test]
fn explicit_request_id_can_link_without_parent_but_ambiguous_rows_cannot() {
    for (session, parent, request, proven, contradiction) in [
        ("session", None, Some("req"), true, false),
        ("session", None, None, false, true),
        ("session", Some("other"), Some("req"), false, true),
        ("session", Some("user"), Some("different"), false, true),
        ("", Some("user"), Some("req"), false, false),
    ] {
        let dir = tempdir().unwrap();
        let db = Storage::open(&dir.path().join("usage.db")).unwrap();
        let path = dir.path().join("log.jsonl");
        let mut rows = turn(session, "user");
        rows[1]["request_id"] = json!("req");
        rows[2]["parentId"] = json!(parent);
        rows[2]["message"]["requestId"] = json!(request);
        write(&path, &rows[..2]);
        let open = scan(&db, dir.path());
        assert_eq!(open.links.len(), usize::from(!session.is_empty()));
        write(&path, &rows);
        for _ in 0..2 {
            let closed = scan(&db, dir.path());
            if contradiction {
                assert!(!closed.complete);
                assert!(closed.activity.contains(&(START, i64::MAX)));
                assert!(closed.activity.contains(&(END, END)));
            } else {
                assert_eq!(closed.activity, [(START, END)]);
            }
            if proven {
                assert_eq!(closed.links, [(START, END, open.links[0].2.clone())]);
            } else {
                assert!(closed.links.is_empty());
            }
        }
    }
}

#[test]
fn duplicate_metering_keys_cannot_reassign_a_completion_to_another_request_or_start() {
    for (session, start, linked) in [
        ("two", START - 1000, false),
        ("two", START, true),
        ("one", START - 1000, true),
    ] {
        let original = turn("one", "user");
        let mut copy = turn(session, "user");
        copy[1]["timestamp"] = json!(start);
        if !linked {
            copy[2]["parentId"] = Value::Null;
        }
        for (first, second) in [(&original, &copy), (&copy, &original)] {
            let dir = tempdir().unwrap();
            let database = dir.path().join("usage.db");
            let db = Storage::open(&database).unwrap();
            write(&dir.path().join("a.jsonl"), first);
            write(&dir.path().join("b.jsonl"), second);
            let check = |merged: Evidence| {
                assert!(merged.complete);
                assert_eq!(merged.activity, [(start, END)]);
                assert_eq!(merged.conflicts, [(start, END)]);
                assert!(merged.links.is_empty());
            };
            check(scan(&db, dir.path()));
            check(scan(&db, dir.path()));
            drop(db);
            fs::remove_file(dir.path().join("b.jsonl")).unwrap();
            check(scan(&Storage::open(&database).unwrap(), dir.path()));
        }
    }
}

#[test]
fn streaming_usage_stays_open_until_the_linked_answer_is_complete() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("turn.jsonl");
    let db = Storage::open(&dir.path().join("usage.db")).unwrap();
    let mut rows = turn("session", "user");
    rows[2]["message"]["stopReason"] = json!("streaming");
    write(&path, &rows);
    let open = retain_codex_in(&db, dir.path(), Some("account"), None).unwrap();
    assert!(open.events.is_empty());
    assert_eq!(open.evidence.activity, [(START, i64::MAX)]);
    assert_eq!(open.evidence.links.len(), 1);
    assert_eq!(scan(&db, dir.path()).links, open.evidence.links);
    rows[2]["message"]["stopReason"] = json!("stop");
    write(&path, &rows);
    let closed = scan(&db, dir.path());
    assert_eq!(closed.activity, [(START, END)]);
    assert_eq!(
        closed.links,
        [(START, END, open.evidence.links[0].2.clone())]
    );
}

const REPLY: i64 = END + 500;

fn streaming_then_reply(provider: &str, parent: Option<&str>) -> [Value; 4] {
    let [header, user, mut streaming] = turn("session", "user");
    streaming["message"]["stopReason"] = json!("streaming");
    let reply = json!({
        "type":"message", "id":"reply", "parentId":parent,
        "timestamp":chrono::DateTime::from_timestamp_millis(REPLY).unwrap(),
        "message":{"role":"assistant","provider":provider,"model":"unpriced",
            "usage":{"input":11,"totalTokens":11}}
    });
    [header, user, streaming, reply]
}

#[test]
fn first_pi_scan_cannot_close_a_stream_with_an_unrelated_assistant() {
    for (provider, parent) in [
        ("openai-codex", Some("other")),
        ("anthropic", Some("user")),
        ("openai-codex", None),
    ] {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("usage.db");
        let path = dir.path().join("turn.jsonl");
        // The very first scan sees both rows. No previously observed gap
        // or pending activity is available to compensate for a bad pairing.
        write(&path, &streaming_then_reply(provider, parent));
        for _ in 0..2 {
            let db = Storage::open(&db_path).unwrap();
            for _ in 0..2 {
                let pi = retain_codex_in(&db, dir.path(), Some("account"), None).unwrap();
                let evidence = pi.evidence;
                assert!(!evidence.complete);
                assert!(evidence.links.is_empty());
                assert!(evidence.activity.contains(&(START, i64::MAX)));
                assert!(!evidence.activity.contains(&(START, REPLY)));
                if provider == "openai-codex" {
                    assert!(evidence.activity.contains(&(REPLY, REPLY)));
                    assert_eq!(pi.events.len(), 1);
                    assert_eq!(pi.events[0].reported_total_tokens, 11);
                } else {
                    assert!(pi.events.is_empty());
                }
            }
        }
    }
}

#[test]
fn v8_receipt_that_lost_a_stream_cannot_certify_silence_after_reopen() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("usage.db");
    let path = dir.path().join("turn.jsonl");
    let rows = streaming_then_reply("anthropic", Some("user"));
    write(&path, &rows);
    let path = path.canonicalize().unwrap();
    let file = fs::File::open(&path).unwrap();
    let fp = log_usage::guarded_fingerprint(&file).unwrap();
    let stamp = log_usage::guarded_file_stamp(&file, fp).unwrap();
    // v8 consumed the in-flight Codex request on this foreign completion.
    // Its only cached fact belonged to the other card, with a valid stamp.
    let foreign = super::parse_line(&rows[3].to_string()).unwrap();
    let envelope = json!({"schema_version":7, "events":[foreign]}).to_string();
    Storage::open(&db_path)
        .unwrap()
        .publish_pi_log(
            &path,
            "account",
            8,
            (fp.size, fp.modified_nanos),
            &stamp,
            &envelope,
            true,
        )
        .unwrap();
    let db = Storage::open(&db_path).unwrap();
    for _ in 0..2 {
        let open = scan(&db, dir.path());
        assert!(!open.complete);
        assert_eq!(open.activity, [(START, i64::MAX)]);
        assert!(open.links.is_empty());
    }
}

#[test]
fn appended_matching_reply_closes_the_original_stream_and_only_that_stream() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("usage.db");
    let path = dir.path().join("turn.jsonl");
    let rows = streaming_then_reply("openai-codex", Some("user"));
    write(&path, &rows[..3]);
    let db = Storage::open(&db_path).unwrap();
    let pending = scan(&db, dir.path());
    assert_eq!(pending.activity, [(START, i64::MAX)]);
    assert_eq!(pending.links.len(), 1);
    write(&path, &rows);
    let closed = scan(&db, dir.path());
    assert!(closed.complete);
    assert_eq!(closed.activity, [(START, REPLY)]);
    assert_eq!(closed.links, [(START, REPLY, pending.links[0].2.clone())]);
    drop(db);
    let db = Storage::open(&db_path).unwrap();
    let hot = scan(&db, dir.path());
    assert!(hot.complete);
    assert_eq!(hot.activity, closed.activity);
    assert_eq!(hot.links, closed.links);
}

#[test]
fn ambiguous_parent_cannot_consume_either_open_pi_turn() {
    let dir = tempdir().unwrap();
    let db = Storage::open(&dir.path().join("usage.db")).unwrap();
    let [header, user, stream, reply] = streaming_then_reply("openai-codex", Some("user"));
    let mut duplicate = user.clone();
    duplicate["timestamp"] = json!(END + 50);
    write(
        &dir.path().join("turn.jsonl"),
        &[header, user, stream, duplicate, reply],
    );
    for _ in 0..2 {
        let evidence = scan(&db, dir.path());
        assert!(!evidence.complete);
        assert!(evidence.links.is_empty());
        assert!(evidence.activity.contains(&(START, i64::MAX)));
        assert!(evidence.activity.contains(&(END + 50, i64::MAX)));
        assert!(evidence.activity.contains(&(REPLY, REPLY)));
    }
}

#[test]
fn late_metering_or_request_conflict_reopens_only_its_interval_and_keeps_other_links() {
    use crate::storage::codex_archive::{checkpoint, Replay};
    use chrono::{DateTime, Duration};

    let metered = |user: &str, input: u64, hour: u64, tier: &str| {
        let mut rows = turn("session", user);
        rows[2]["message"]["serviceTier"] = json!(tier);
        rows[2]["message"]["usage"] = json!({
            "input":input,"output":7,"cacheRead":2,"cacheWrite":10,"cacheWrite1h":hour,
            "totalTokens":input+19
        });
        rows
    };
    let original = metered("user", 100, 6, "standard");
    let cut = DateTime::from_timestamp_millis(END + 3_600_000).unwrap();
    let shift = Duration::days(40).num_milliseconds();
    let mut current = turn("current", "unrelated");
    current[1]["timestamp"] = json!(START + shift);
    current[2]["timestamp"] = json!(END + shift);
    for other in [
        metered("different", 100, 6, "standard"),
        metered("user", 200, 6, "standard"),
        metered("user", 100, 8, "standard"),
        metered("user", 100, 6, "priority"),
    ] {
        for (first, late) in [(&original, &other), (&other, &original)] {
            let dir = tempdir().unwrap();
            let root = dir.path();
            let database = root.join("usage.db");
            let db = Storage::open(&database).unwrap();
            write(&root.join("original.jsonl"), first);
            write(&root.join("current.jsonl"), &current);
            let before = scan(&db, root);
            assert!(before.complete && before.conflicts.is_empty());
            assert_eq!(before.links.len(), 2);
            let unaffected = before
                .links
                .into_iter()
                .find(|(a, _, _)| *a == START + shift)
                .unwrap();
            let replay = Replay {
                id: "account",
                pricing: "rates",
                native: &[],
            };
            let week = serde_json::from_value(json!({
                "startedAt":cut-Duration::weeks(1), "endedAt":cut, "scheduledResetAt":cut,
                "usage":{"tokens":1,"estimatedCostUsd":3.0,"estimateComplete":true}
            }))
            .unwrap();
            db.codex_refresh(|tx| {
                checkpoint(tx, &replay, None, cut + Duration::days(40), &[week])?;
                Ok(())
            })
            .unwrap();
            assert!(db.archive_valid("account", cut).unwrap());
            let path = root.join("late.jsonl");
            write(&path, late);
            let check = |db: &Storage| {
                let pi = retain_codex_in(db, root, Some("account"), Some(cut)).unwrap();
                assert!(!db.archive_valid("account", cut).unwrap());
                assert_eq!(pi.events.len(), 2);
                assert!(pi.evidence.complete);
                assert_eq!(pi.evidence.conflicts, [(START, END)]);
                assert_eq!(pi.evidence.activity.len(), 2);
                assert!(pi.evidence.activity.contains(&(START, END)));
                assert_eq!(
                    pi.evidence.links.as_slice(),
                    std::slice::from_ref(&unaffected)
                );
            };
            check(&db);
            check(&db);
            drop(db);
            fs::remove_file(path).unwrap();
            let reopened = Storage::open(&database).unwrap();
            check(&reopened);
            fs::write(root.join("broken.jsonl"), [0xff]).unwrap();
            let failed = scan(&reopened, root);
            assert!(!failed.complete);
            assert!(failed.links.is_empty());
            assert_eq!(failed.conflicts, [(START, END)]);
        }
    }
}

#[test]
fn an_unverified_clock_cannot_localize_a_metering_conflict() {
    let dir = tempdir().unwrap();
    let database = dir.path().join("usage.db");
    let path = dir.path().join("turn.jsonl");
    let mut row = turn("session", "user")[2].clone();
    row["timestamp"] = json!("2026-07-12T10:00:00");
    row["message"]["serviceTier"] = json!("priority");
    row["message"]["service_tier"] = json!("standard");
    write(&path, std::slice::from_ref(&row));
    let check = || {
        let observed = scan(&Storage::open(&database).unwrap(), dir.path());
        assert!(!observed.complete);
        assert!(observed.conflicts.is_empty());
        assert!(observed.links.is_empty());
        assert_eq!(observed.activity.len(), 1);
    };
    check();
    fs::remove_file(&path).unwrap();
    check();
    row["timestamp"] = json!("2026-07-12T10:00:00Z");
    write(&path, &[row]);
    let dated = scan(&Storage::open(&database).unwrap(), dir.path());
    assert!(dated.complete);
    assert_eq!(dated.conflicts, dated.activity);
    assert_eq!(dated.conflicts.len(), 1);
}

#[test]
fn legacy_pi_conflict_without_a_start_is_a_point_veto_not_an_outage() {
    let dir = tempdir().unwrap();
    let database = dir.path().join("usage.db");
    let fact = json!({
        "id":"legacy", "timestamp":chrono::DateTime::from_timestamp_millis(END).unwrap(),
        "card_id":"codex", "model":"old", "reported_total_tokens":7, "codex_conflict":true,
        "tokens":{"input":7,"cache_write_5m":0,"cache_write_1h":0,"cache_read":0,"output":0}
    });
    Storage::open(&database)
        .unwrap()
        .record_usage_events("pi", "account", 1, &[fact], log_usage::usage_event_key)
        .unwrap();
    let existing = scan(&Storage::open(&database).unwrap(), dir.path());
    assert!(existing.complete);
    assert_eq!(existing.activity, [(END, END)]);
    assert_eq!(existing.conflicts, [(END, END)]);
    assert!(existing.links.is_empty());
}
