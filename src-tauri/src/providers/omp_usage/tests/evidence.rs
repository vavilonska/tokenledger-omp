use chrono::{DateTime, TimeZone, Utc};
use rusqlite::Connection;
use serde_json::json;

use super::super::{history, retain_home, weekly_anchors};
use super::{create_databases, message, tempdir, write_session};
use crate::{
    providers::{codex::observations::Point, log_usage::LogFileFingerprint},
    storage::Storage,
};
use std::fs;

#[test]
fn main_window_preserves_real_milliseconds_zero_and_separate_generations() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE usage_history(recorded_at INTEGER, resets_at INTEGER,
            used_fraction REAL, account_id TEXT COLLATE NOCASE, limit_id TEXT,
            label TEXT, provider TEXT, is_cached INTEGER);
         INSERT INTO usage_history VALUES
            (1783864800123,1784469500000,1.0,'a','openai-codex:primary','7 days','openai-codex',0),
            (1783864800123,1784469500000,1.0,'a','openai-codex:primary','7 days','openai-codex',0),
            (1783864800124,1784469600001,0.0,'a','openai-codex:secondary','7 days','openai-codex',0),
            (1783864800125,1784469600001,NULL,'a','openai-codex:secondary','7 days','openai-codex',0),
            (1783864800126,1784469600001,0.125,'a','openai-codex:secondary','7 days','openai-codex',0),
            (1783864800127,1784469600001,0.4,'a','openai-codex:spark:secondary','7 days','openai-codex',0),
            (1783864800128,1784469600001,0.5,'A','openai-codex:secondary','7 days','openai-codex',0),
            (1783864800129,1784469600001,0.6,'a','openai-codex:secondary','5 hours','openai-codex',0),
            (1783864800130,1784469600001,0.7,'a','openai-codex:secondary','7 days','openai-codex',1),
            (1783864800131,1784469600001,0.8,'a','openai-codex:secondary','7 days','openai-codex',0);",
    ).unwrap();
    let now = DateTime::from_timestamp_millis(1783864800130).unwrap();
    let evidence = history::read(&db, "a", now, None).unwrap();
    assert!(evidence.complete);
    assert_eq!(
        evidence.points,
        [
            Point {
                at_ms: 1783864800123,
                reset_ms: 1784469500000,
                percent: 100.0
            },
            Point {
                at_ms: 1783864800124,
                reset_ms: 1784469600001,
                percent: 0.0
            },
            Point {
                at_ms: 1783864800126,
                reset_ms: 1784469600001,
                percent: 12.5
            },
        ]
    );
    let anchors = weekly_anchors(&evidence.points);
    assert_eq!(
        anchors[0].exhausted_at.unwrap().timestamp_millis(),
        1783864800123
    );
    assert_eq!(anchors[1].used_percent, 12.5);
    assert_eq!(anchors[1].exhausted_at, None);
}

#[test]
fn cursor_revisits_replaced_samples_and_late_inserts_without_replaying_old_rows() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE usage_history(recorded_at INTEGER NOT NULL, resets_at INTEGER,
            used_fraction REAL, account_id TEXT, label TEXT, provider TEXT);
         CREATE INDEX history_time ON usage_history(recorded_at);
         INSERT INTO usage_history VALUES
            (1783800000000,1784400000000,0.1,'a','7 days','openai-codex'),
            (1783850000000,1784400000000,0.2,'a','7 days','openai-codex');",
    )
    .unwrap();
    let now = DateTime::from_timestamp_millis(1783864800000).unwrap();
    let first = history::read(&db, "a", now, None).unwrap();
    let cursor = first.points.last().unwrap().at_ms;
    db.execute_batch(
        "UPDATE usage_history SET recorded_at=1783850000123,used_fraction=0.3 WHERE rowid=2;
         INSERT INTO usage_history VALUES
            (1783810000000,1784400000000,0.15,'a','7 days','openai-codex');",
    )
    .unwrap();
    let next = history::read(&db, "a", now, Some(cursor)).unwrap();
    assert_eq!(
        next.points,
        [
            Point {
                at_ms: 1783810000000,
                reset_ms: 1784400000000,
                percent: 15.0
            },
            Point {
                at_ms: 1783850000123,
                reset_ms: 1784400000000,
                percent: 30.0
            },
        ]
    );
}

#[test]
fn retained_activity_includes_zero_memory_unknown_and_open_turns_but_not_fork_copies() {
    let directory = tempdir().unwrap();
    let home = directory.path();
    let storage = Storage::open(&home.join("usage.db")).unwrap();
    create_databases(home, "account-a");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let at = 1783864800000_i64;
    let mut zero = message("cancelled", "2026-07-12T14:00:01Z");
    zero["message"]["usage"] = json!({"totalTokens":0});
    zero["message"]["stopReason"] = "aborted".into();
    let mut unknown = message("unpriced", "2026-07-12T14:00:02Z");
    unknown["message"]["timestamp"] = (at + 1500).into();
    unknown["message"]["model"] = "not-in-catalog".into();
    let memory = json!({"type":"model_usage","timestamp":at+3000,
        "id":"memory","purpose":"memory","model":"unknown","provider":"openai-codex",
        "usage":{"input":1,"totalTokens":1}});
    write_session(home, "more.jsonl", &[zero, unknown.clone(), memory]);
    write_session(home, "copy.jsonl", &[unknown]);
    let scan = || retain_home(&storage, home, now, Some("account-a"), None).unwrap();
    for _ in 0..2 {
        let usage = scan();
        assert!(usage.evidence.complete);
        assert_eq!(
            usage.evidence.activity,
            [
                (at, at),
                (at + 1000, at + 1000),
                (at + 1500, at + 2000),
                (at + 3000, at + 3000)
            ]
        );
        assert_eq!(
            usage.events.iter().map(|event| event.total).sum::<u64>(),
            361
        );
    }
    write_session(
        home,
        "pending.jsonl",
        &[json!({
            "type":"message","timestamp":at+4000,"message":{"role":"user"}
        })],
    );
    let usage = scan();
    assert!(!usage.evidence.complete);
    assert!(usage.evidence.activity.contains(&(at + 4000, i64::MAX)));
    assert!(
        !retain_home(&storage, home, now, Some("another"), None)
            .unwrap()
            .evidence
            .complete
    );
}

#[test]
fn uncertain_omp_times_and_reads_never_become_clean_cache_hits() {
    let directory = tempdir().unwrap();
    let home = directory.path();
    let storage = Storage::open(&home.join("usage.db")).unwrap();
    create_databases(home, "a");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    write_session(home, "unknown.jsonl", &[message("broken", "not-a-time")]);
    let path = home
        .join("agent/sessions/unknown.jsonl")
        .canonicalize()
        .unwrap();
    let stamp = LogFileFingerprint::from_metadata(&fs::metadata(&path).unwrap()).unwrap();
    let identity = crate::hashing::sha256_hex(b"a");
    for v in [13, 14, 15] {
        storage.save_log_events("omp", &path, stamp.size, stamp.modified_nanos,
            &json!({"schema_version":v,"identity_hash":crate::hashing::sha256_hex(identity.as_bytes()),"events":[]}).to_string()).unwrap();
        for _ in 0..2 {
            let usage = retain_home(&storage, home, now, Some("a"), None).unwrap();
            assert!(!usage.evidence.complete);
            assert_eq!(usage.events[0].total, 180);
        }
    }
    fs::write(path, [0xff]).unwrap();
    assert!(
        !retain_home(&storage, home, now, Some("a"), None)
            .unwrap()
            .evidence
            .complete
    );
}

#[test]
fn committed_omp_receipt_reuses_zero_activity_without_a_second_ledger_write() {
    let directory = tempdir().unwrap();
    let home = directory.path();
    let database = home.join("usage.db");
    create_databases(home, "a");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let mut zero = message("cancelled", "2026-07-12T14:00:01Z");
    zero["message"]["usage"] = json!({"totalTokens":0});
    write_session(home, "zero.jsonl", &[zero]);
    let scan = |storage: &Storage| retain_home(storage, home, now, Some("a"), None).unwrap();
    let initial = scan(&Storage::open(&database).unwrap());
    assert!(initial.evidence.complete);
    assert_eq!(
        initial.evidence.activity,
        [
            (1783864800000, 1783864800000),
            (1783864801000, 1783864801000),
        ]
    );
    let db = Connection::open(&database).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_rejournal BEFORE INSERT ON local_usage_events
         WHEN NEW.provider_id='omp' BEGIN SELECT RAISE(ABORT,'read only'); END;",
    )
    .unwrap();
    let storage = Storage::open(&database).unwrap();
    let warmed = scan(&storage);
    assert!(warmed.evidence.complete);
    assert_eq!(warmed.evidence.activity, initial.evidence.activity);
    assert_eq!(warmed.events[0].total, 180);

    // A lost ledger is not a successful replay, even when the parser caches
    // and their files survive. Restore a missing journal from its owned cache.
    db.execute_batch(
        "DROP TRIGGER refuse_rejournal;
        DELETE FROM local_usage_events WHERE provider_id='omp';",
    )
    .unwrap();
    fs::remove_file(home.join("agent/sessions/zero.jsonl")).unwrap();
    let restored = scan(&storage);
    assert!(restored.evidence.complete);
    assert_eq!(restored.evidence.activity, initial.evidence.activity);
    assert_eq!(restored.events[0].total, 180);
}

#[test]
fn receipts_replay_uncertainty_and_expire_only_inactive_historical_turns() {
    use std::time::{Duration, UNIX_EPOCH};
    let dir = tempdir().unwrap();
    let home = dir.path();
    let db = home.join("ledger.db");
    create_databases(home, "a");
    let at = 1783864800000_i64;
    let now = DateTime::from_timestamp_millis(at + 1000).unwrap();
    let question = json!({"type":"message","id":"question","timestamp":at,
        "message":{"role":"user","provider":"openai-codex"}});
    let path = home.join("agent/sessions/old.jsonl");
    write_session(home, "old.jsonl", std::slice::from_ref(&question));
    let set_mtime = |ms: i64| {
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(ms as u64))
            .unwrap();
    };
    set_mtime(at);
    let scan = |when| {
        retain_home(&Storage::open(&db).unwrap(), home, when, Some("a"), None)
            .unwrap()
            .evidence
    };
    let first = scan(now);
    assert!(first.activity.contains(&(at, i64::MAX)));
    assert_eq!(first.links.len(), 1);
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER no_reparse BEFORE INSERT ON omp_log_receipts
         BEGIN SELECT RAISE(ABORT,'unexpected receipt rewrite'); END;",
    )
    .unwrap();
    let warm = scan(now + chrono::Duration::days(6));
    assert_eq!(warm.links, first.links);
    assert_eq!(warm.activity, first.activity);
    let later = now + chrono::Duration::days(60);
    let old = scan(later);
    assert!(old.complete && old.links.is_empty());
    assert!(old.activity.iter().all(|&(_, end)| end != i64::MAX));
    // Archived open turns clamp cleanly to closed activity rather than emitting conflict vetoes.
    assert!(old.conflicts.is_empty());
    assert!(old.activity.contains(&(at, at)));
    assert_eq!(
        conn.query_row("SELECT count(*) FROM omp_open_activity", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    conn.execute_batch("DROP TRIGGER no_reparse").unwrap();
    set_mtime(later.timestamp_millis());
    assert!(scan(later).activity.contains(&(at, i64::MAX)));

    let mut uncertain = question;
    uncertain["timestamp"] = json!(later.timestamp_millis());
    uncertain["message"] = json!({"role":"user"});
    write_session(home, "old.jsonl", &[uncertain]);
    set_mtime(at);
    for _ in 0..2 {
        let current = scan(later);
        assert!(!current.complete);
        assert!(current
            .activity
            .contains(&(later.timestamp_millis(), i64::MAX)));
    }
}

#[test]
fn same_size_same_mtime_replacement_cannot_hide_an_open_turn() {
    let directory = tempdir().unwrap();
    let home = directory.path();
    create_databases(home, "a");
    let storage = Storage::open(&home.join("usage.db")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let scan = || retain_home(&storage, home, now, Some("a"), None).unwrap();
    let old = home.join("agent/sessions/parent.jsonl");
    let metadata = fs::metadata(&old).unwrap();
    assert!(scan().evidence.complete);
    let replacement = home.join("replacement");
    let mut data = format!(
        "{}\n{}\n",
        json!({"type":"session","id":"other"}),
        json!({"type":"message","timestamp":1783864804000_i64,"message":{"role":"user"}})
    );
    assert!(data.len() < metadata.len() as usize);
    data.extend(std::iter::repeat_n(
        ' ',
        metadata.len() as usize - data.len(),
    ));
    fs::write(&replacement, data).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(metadata.modified().unwrap())
        .unwrap();
    fs::rename(&replacement, &old).unwrap();
    let old_key = LogFileFingerprint::from_metadata(&metadata);
    assert_eq!(
        old_key,
        LogFileFingerprint::from_metadata(&fs::metadata(&old).unwrap())
    );
    for _ in 0..2 {
        let observed = scan();
        assert!(!observed.evidence.complete);
        assert!(observed
            .evidence
            .activity
            .contains(&(1783864804000, i64::MAX)));
        assert_eq!(observed.events[0].total, 180);
    }
}

#[test]
fn recovery_rejects_foreign_and_retired_large_payloads_before_reading_damaged_events() {
    let directory = tempdir().unwrap();
    let home = directory.path();
    create_databases(home, "a");
    let storage = Storage::open(&home.join("usage.db")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let expected = crate::hashing::sha256_hex(crate::hashing::sha256_hex(b"a").as_bytes());
    let other = crate::hashing::sha256_hex(b"other");
    let damaged = |owner: &str| {
        format!(
            "{{\"schema_version\":16,\"identity_hash\":\"{owner}\",\"events\":[{}",
            "[0],".repeat(1024)
        )
    };
    let scan = || retain_home(&storage, home, now, Some("a"), None).unwrap();
    let missing = home.join("agent/sessions/deleted.jsonl");
    storage
        .save_log_events("omp", &missing, 0, 0, &damaged(&other))
        .unwrap();
    storage
        .save_log_events(
            "omp",
            &home.join("retired.jsonl"),
            0,
            0,
            &damaged(&expected),
        )
        .unwrap();
    let safe = scan();
    assert!(safe.evidence.complete);
    assert_eq!(safe.events[0].total, 180);
    storage
        .save_log_events("omp", &missing, 0, 0, &damaged(&expected))
        .unwrap();
    let incomplete = scan();
    assert!(!incomplete.evidence.complete);
    assert_eq!(incomplete.events[0].total, 180);
}

#[test]
fn image_veto_survives_receipt_reopen_and_deletion_without_metering() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("local.db");
    let at = 1783864800000_i64;
    let now = DateTime::from_timestamp_millis(at + 6000).unwrap();
    let owner = crate::hashing::sha256_hex(b"a");
    let image = json!({"type":"model_usage","id":"side","timestamp":at+2500,
        "provider":"openai-codex","model":"text-model","purpose":"image-gen",
        "usage":{"input":700,"totalTokens":700}});
    let mut dedicated = message("dedicated", "2026-07-12T14:00:04Z");
    dedicated["message"]["model"] = json!("gpt-image-2-codex");
    dedicated["message"]["timestamp"] = json!(at + 3000);
    write_session(home, "images.jsonl", &[image.clone(), dedicated]);
    write_session(home, "copy.jsonl", &[image]);
    let check = |storage: &Storage| {
        let usage = retain_home(storage, home, now, Some("a"), None).unwrap();
        assert!(usage.evidence.complete);
        let mut activity = usage.evidence.activity;
        activity.sort_unstable();
        assert_eq!(
            activity,
            [(at, at), (at + 2500, at + 2500), (at + 3000, at + 4000)]
        );
        assert_eq!(usage.events.iter().map(|e| e.total).sum::<u64>(), 180);
        let facts: Vec<serde_json::Value> = storage.load_usage_events("omp", &owner, 1).unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0]["id"], "abc01234");
    };
    let storage = Storage::open(&db).unwrap();
    check(&storage);
    check(&storage);
    drop(storage);
    let storage = Storage::open(&db).unwrap();
    check(&storage);
    fs::remove_file(home.join("agent/sessions/images.jsonl")).unwrap();
    fs::remove_file(home.join("agent/sessions/copy.jsonl")).unwrap();
    check(&storage);
    drop(storage);
    check(&Storage::open(&db).unwrap());
}

#[test]
fn legacy_image_facts_and_deleted_cache_veto_but_never_displace_text() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let storage = Storage::open(&home.join("local.db")).unwrap();
    let owner = crate::hashing::sha256_hex(b"a");
    let at = 1783864800000_i64;
    let image = |id: &str, time: i64| {
        json!({"type":"model_usage","id":id,"timestamp":time,
        "provider":"openai-codex","model":"gpt-image-2-codex","usage":{"input":123}})
    };
    write_session(
        home,
        "old.jsonl",
        &[image("legacy", at + 1000), image("cached", at + 2000)],
    );
    let path = home
        .join("agent/sessions/old.jsonl")
        .canonicalize()
        .unwrap();
    let facts = super::super::parse_jsonl(&fs::read_to_string(&path).unwrap());
    storage
        .record_usage_events("omp", &owner, 1, &facts[..1], super::super::event_key)
        .unwrap();
    storage
        .save_log_events(
            "omp",
            &path,
            0,
            0,
            &json!({
                "schema_version":15,"identity_hash":crate::hashing::sha256_hex(owner.as_bytes()),
                "events":&facts[1..]
            })
            .to_string(),
        )
        .unwrap();
    fs::remove_file(&path).unwrap();
    for _ in 0..2 {
        let now = DateTime::from_timestamp_millis(at + 5000).unwrap();
        let usage = retain_home(&storage, home, now, Some("a"), None).unwrap();
        assert_eq!(usage.events.iter().map(|e| e.total).sum::<u64>(), 180);
        assert!(usage.evidence.activity.contains(&(at + 1000, at + 1000)));
        assert!(usage.evidence.activity.contains(&(at + 2000, at + 2000)));
        let facts: Vec<serde_json::Value> = storage.load_usage_events("omp", &owner, 1).unwrap();
        assert_eq!(facts.len(), 2);
        assert!(facts.iter().all(|event| event["id"] != "cached"));
    }
}

#[test]
fn assumed_utc_never_certifies_omp_silence_but_preserves_metering() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let storage = Storage::open(&home.join("local.db")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    for (outer, inner, complete) in [
        ("2026-07-12T14:00:00", "2026-07-12T13:59:00Z", false),
        ("2026-07-12T14:00:00Z", "2026-07-12T13:59:00", false),
        ("2026-07-12 14:00:00 UTC", "2026-07-12T15:59:00+02:00", true),
    ] {
        let mut entry = message("abc01234", outer);
        entry["message"]["timestamp"] = inner.into();
        write_session(home, "parent.jsonl", &[entry]);
        for _ in 0..2 {
            let usage = retain_home(&storage, home, now, Some("a"), None).unwrap();
            assert_eq!(usage.evidence.complete, complete);
            assert_eq!(usage.events[0].total, 180);
        }
    }
}

#[test]
fn image_replay_uses_the_actual_archive_boundary_and_reopens_on_late_input() {
    use crate::storage::codex_archive::{checkpoint, Replay};
    let dir = tempdir().unwrap();
    let home = dir.path();
    let db = home.join("local.db");
    create_databases(home, "a");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let cut = now - chrono::Duration::days(35) + chrono::Duration::milliseconds(123);
    let start = cut.timestamp_millis() - 600_000;
    let old = (start - 1, start - 1);
    let spanning = (start - 100, start);
    let recent = (start + 1_200_001, start + 1_200_001);
    let owner = crate::hashing::sha256_hex(b"a");
    let request = Replay {
        id: "archive-a",
        pricing: "rates",
        native: &[],
    };
    let image = |id: &str, (a, b): (i64, i64)| {
        json!({
            "type":"message","id":id,"timestamp":b,
            "message":{"role":"assistant","provider":"openai-codex","timestamp":a,
            "model":"gpt-image-2-codex","usage":{"input":1}}
        })
    };
    write_session(
        home,
        "images.jsonl",
        &[image("old", old), image("span", spanning)],
    );
    let scan = |storage: &Storage| {
        retain_home(storage, home, now, Some("a"), Some((None, &request))).unwrap()
    };
    let storage = Storage::open(&db).unwrap();
    let cold = scan(&storage);
    assert_eq!(cold.replay_from, None);
    assert!(cold.evidence.activity.contains(&old));
    assert!(cold.evidence.activity.contains(&spanning));
    let cycle = serde_json::from_value(json!({
        "startedAt":cut-chrono::Duration::weeks(1),"endedAt":cut,"scheduledResetAt":cut,
        "usage":{"tokens":1,"estimatedCostUsd":3.0,"estimateComplete":true}
    }))
    .unwrap();
    storage
        .codex_refresh(|db| {
            checkpoint(db, &request, Some(&owner), now, &[cycle])?;
            Ok(())
        })
        .unwrap();
    // Neither an unrelated account's earlier veto nor activity just beyond
    // the archived guard should force a global replay.
    let foreign = (start + 10, start + 20);
    storage
        .record_omp_images("other", &[("other-event".into(), foreign.0, foreign.1)])
        .unwrap();
    write_session(home, "recent.jsonl", &[image("recent", recent)]);
    let assert_tail = |storage: &Storage| {
        let tail = scan(storage);
        assert_eq!(tail.replay_from, Some(cut));
        assert!(tail.evidence.activity.contains(&spanning));
        assert!(tail.evidence.activity.contains(&recent));
        assert!(!tail.evidence.activity.contains(&old));
        assert!(!tail.evidence.activity.contains(&foreign));
    };
    assert_tail(&storage);
    assert_tail(&storage);
    drop(storage);
    let storage = Storage::open(&db).unwrap();
    assert_tail(&storage);
    // Inclusive guard on the closed side: an insert at cut + 10 minutes
    // invalidates the checkpoint during this scan, not the following one.
    let late = (start + 1_200_000, start + 1_200_000);
    write_session(home, "late.jsonl", &[image("late", late)]);
    let assert_full = |storage: &Storage| {
        let reopened = scan(storage);
        assert_eq!(reopened.replay_from, None);
        for span in [old, spanning, recent, late] {
            assert!(reopened.evidence.activity.contains(&span));
        }
        assert!(!reopened.evidence.activity.contains(&foreign));
        assert_eq!(reopened.events[0].total, 180);
    };
    assert_full(&storage);
    drop(storage);
    fs::remove_dir_all(home.join("agent/sessions")).unwrap();
    assert_full(&Storage::open(&db).unwrap());
}

#[test]
fn mismatched_profile_cannot_supply_an_owner_or_its_image_vetoes() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let store = Storage::open(&home.join("local.db")).unwrap();
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let at = now.timestamp_millis() - 1000;
    let owner = crate::hashing::sha256_hex(b"a");
    store
        .record_omp_images(&owner, &[("image".into(), at, at)])
        .unwrap();
    let valid = retain_home(&store, home, now, Some("a"), None).unwrap();
    assert!(valid.evidence.activity.contains(&(at, at)));
    assert_eq!(valid.owner, Some(owner));
    for account in [Some("b"), None] {
        let rejected = retain_home(&store, home, now, account, None).unwrap();
        assert!(!rejected.evidence.complete);
        assert!(rejected.owner.is_none());
        assert!(rejected.replay_from.is_none());
        assert!(rejected.evidence.activity.is_empty());
        assert!(rejected.evidence.points.is_empty());
        assert!(rejected.events.is_empty());
    }
}

#[test]
fn a_proven_open_turn_does_not_hide_a_simultaneous_omp_read_failure() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("local.db");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let start = now.timestamp_millis() - 2000;
    let user = json!({"type":"message","timestamp":start,
        "message":{"role":"user","provider":"openai-codex"}});
    write_session(home, "active.jsonl", std::slice::from_ref(&user));
    let scan = |storage: &Storage| {
        retain_home(storage, home, now, Some("a"), None)
            .unwrap()
            .evidence
    };
    let storage = Storage::open(&db).unwrap();
    for _ in 0..2 {
        let open = scan(&storage);
        assert!(open.complete);
        assert!(open.activity.contains(&(start, i64::MAX)));
    }
    let broken = home.join("agent/sessions/unreadable.jsonl");
    fs::write(&broken, [0xff]).unwrap();
    let concurrent = scan(&storage);
    assert!(!concurrent.complete);
    assert!(concurrent.activity.contains(&(start, i64::MAX)));
    drop(storage);
    let storage = Storage::open(&db).unwrap();
    assert!(!scan(&storage).complete);
    fs::remove_file(broken).unwrap();
    write_session(
        home,
        "active.jsonl",
        &[user, message("reply", "2026-07-12T14:59:59Z")],
    );
    let closed = scan(&storage);
    assert!(closed.complete);
    assert!(closed.activity.contains(&(start, start + 1000)));
    assert!(!closed.activity.iter().any(|&(_, b)| b == i64::MAX));
}

#[test]
fn only_the_original_session_and_explicit_parent_can_close_an_omp_turn() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("local.db");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let start = now.timestamp_millis() - 2000;
    let end = start + 1000;
    let file = home.join("agent/sessions/turn.jsonl");
    let write = |session: &str, user: &str, reply: Option<(&str, &str)>| {
        let header = json!({"type":"session","id":session});
        let question = json!({"type":"message","id":user,"timestamp":start,
            "message":{"role":"user","provider":"openai-codex"}});
        let mut data = format!("{header}\n{question}\n");
        if let Some((id, parent)) = reply {
            let mut answer = message(id, "2026-07-12T14:59:59Z");
            answer["parentId"] = json!(parent);
            data.push_str(&answer.to_string());
        }
        fs::write(&file, data).unwrap();
    };
    let scan = |store: &Storage| {
        retain_home(store, home, now, Some("a"), None)
            .unwrap()
            .evidence
    };
    let store = Storage::open(&db).unwrap();
    write("first-session", "first-question", None);
    let mut pending = scan(&store);
    assert!(pending.complete);
    let (a, b, key) = pending.links.pop().unwrap();
    assert_eq!((a, b), (start, i64::MAX));
    assert_eq!(key.len(), 64);
    assert!(key.bytes().all(|v| v.is_ascii_hexdigit()));
    fs::rename(&file, home.join("removed.jsonl")).unwrap();
    write(
        "second-session",
        "first-question",
        Some(("other", "first-question")),
    );
    let foreign = scan(&store);
    assert!(foreign.activity.contains(&(start, end)));
    assert_eq!(foreign.links.len(), 1);
    assert_ne!(foreign.links[0].2, key);
    write(
        "first-session",
        "another-question",
        Some(("unrelated", "another-question")),
    );
    let unrelated = scan(&store);
    assert!(unrelated.links.iter().all(|(_, _, link)| link != &key));
    write(
        "first-session",
        "first-question",
        Some(("wrong-parent", "another-question")),
    );
    assert!(scan(&store).links.iter().all(|(_, _, link)| link != &key));
    write(
        "first-session",
        "first-question",
        Some(("correct", "first-question")),
    );
    let expected = (start, end, key);
    for _ in 0..2 {
        assert!(scan(&store).links.contains(&expected));
    }
    drop(store);
    fs::remove_file(&file).unwrap();
    assert!(scan(&Storage::open(&db).unwrap()).links.contains(&expected));
}

#[test]
fn omp_dispatch_before_prompt_flush_preserves_the_exact_pending_link_on_replay() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("local.db");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let written = now.timestamp_millis() - 2000;
    let end = written + 1000;
    let user = json!({"type":"message","id":"user","timestamp":written,
        "message":{"role":"user","provider":"openai-codex","timestamp":written-42}});
    let mut reply = message("reply", "2026-07-12T14:59:59Z");
    reply["parentId"] = json!("note");
    reply["message"]["timestamp"] = json!(written - 5);
    reply["message"]["stopReason"] = json!("toolUse");
    let scan = |store: &Storage| {
        retain_home(store, home, now, Some("a"), None)
            .unwrap()
            .evidence
    };
    let store = Storage::open(&db).unwrap();
    write_session(home, "turn.jsonl", std::slice::from_ref(&user));
    let (start, until, key) = scan(&store).links.pop().unwrap();
    assert_eq!((start, until), (written, i64::MAX));
    let note = json!({"type":"custom","id":"note","parentId":"user"});
    write_session(home, "turn.jsonl", &[user, note, reply]);
    let expected = (written, end, key);
    let check = |store: &Storage| {
        let evidence = scan(store);
        assert!(evidence.complete);
        assert!(evidence.conflicts.is_empty());
        assert!(evidence.activity.contains(&(written - 5, end)));
        assert!(evidence.activity.contains(&(written, end)));
        assert!(!evidence.activity.iter().any(|&(_, b)| b == i64::MAX));
        assert_eq!(evidence.links.as_slice(), std::slice::from_ref(&expected));
    };
    check(&store);
    check(&store);
    drop(store);
    fs::remove_file(home.join("agent/sessions/turn.jsonl")).unwrap();
    check(&Storage::open(&db).unwrap());
}

#[test]
fn a_matching_request_id_needs_a_session_and_no_conflicting_provenance() {
    use super::super::activity::JournalActivity;
    let user = json!({"type":"message","id":"question","timestamp":"2026-07-12T14:00:00Z",
        "message":{"role":"user","provider":"openai-codex","request_id":"job-a"}});
    let mut answer = message("reply", "2026-07-12T14:01:00Z");
    answer["requestId"] = json!("job-a");
    let mut activity = JournalActivity::default();
    activity.observe(&user);
    assert!(activity.pending_link(None).is_none());
    let key = activity.pending_link(Some("session")).unwrap().2;
    activity.observe(&answer);
    assert_eq!(activity.take_closed_link(Some("session")), Some(key));
    let mut wrong_parent = answer.clone();
    wrong_parent["parentId"] = json!("not-the-question");
    let mut wrong_request = answer.clone();
    wrong_request["parentId"] = json!("question");
    wrong_request["message"]["request_id"] = json!("job-b");
    let mut unknown_time = answer.clone();
    unknown_time["timestamp"] = json!("2026-07-12T14:01:00");
    for invalid in [
        wrong_parent,
        wrong_request,
        unknown_time,
        message("reply", "2026-07-12T14:01:00Z"),
    ] {
        let mut activity = JournalActivity::default();
        activity.observe(&user);
        activity.observe(&invalid);
        assert!(activity.take_closed_link(Some("session")).is_none());
    }
    let mut ambiguous = JournalActivity::default();
    ambiguous.observe(&user);
    ambiguous.observe(&user);
    assert!(ambiguous.pending_link(Some("session")).is_none());
    ambiguous.observe(&answer);
    assert!(ambiguous.take_closed_link(Some("session")).is_none());
}

#[test]
fn late_omp_open_intervals_revoke_only_overlapping_archives_before_replay() {
    use crate::storage::codex_archive::{checkpoint, Replay};
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("local.db");
    let owner = crate::hashing::sha256_hex(b"a");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let cut = now - chrono::Duration::days(65);
    let guard = cut.timestamp_millis() + 600_000;
    let request = Replay {
        id: "archive-a",
        pricing: "rates",
        native: &[],
    };
    let scan =
        |store: &Storage| retain_home(store, home, now, Some("a"), Some((None, &request))).unwrap();
    let seal = |store: &Storage| {
        let cycle = serde_json::from_value(json!({
            "startedAt":cut-chrono::Duration::weeks(1),"endedAt":cut,"scheduledResetAt":cut,
            "usage":{"tokens":1,"estimatedCostUsd":3.0,"estimateComplete":true}
        }))
        .unwrap();
        store
            .codex_refresh(|db| {
                checkpoint(db, &request, Some(&owner), now, &[cycle])?;
                Ok(())
            })
            .unwrap();
    };
    let open = |time: i64| {
        let question = json!({"type":"message","timestamp":time,"id":"question",
            "message":{"role":"user","provider":"openai-codex"}});
        let pending = json!({"type":"message","timestamp":time+10,"id":"stream","parentId":"question",
            "message":{"role":"assistant","provider":"openai-codex","model":"text-model",
                "stopReason":"streaming","usage":{"input":500,"totalTokens":500}}});
        write_session(home, "pending.jsonl", &[question, pending]);
        fs::File::options()
            .write(true)
            .open(home.join("agent/sessions/pending.jsonl"))
            .unwrap()
            .set_modified(now.into())
            .unwrap();
    };
    let store = Storage::open(&db).unwrap();
    assert_eq!(scan(&store).replay_from, None);
    seal(&store);
    store.sync_omp_open("other", Some(guard)).unwrap();
    open(guard + 1);
    assert_eq!(scan(&store).replay_from, Some(cut));
    let file = home.join("agent/sessions/pending.jsonl");
    fs::remove_file(&file).unwrap();
    assert_eq!(scan(&store).replay_from, Some(cut));
    open(guard);
    let inserted = scan(&store);
    assert!(inserted.evidence.activity.contains(&(guard, i64::MAX)));
    assert_eq!(inserted.replay_from, None);
    let facts: Vec<serde_json::Value> = store.load_usage_events("omp", &owner, 1).unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0]["id"], "abc01234");
    seal(&store);
    drop(store);
    let store = Storage::open(&db).unwrap();
    assert_eq!(scan(&store).replay_from, Some(cut));
    open(guard - 1);
    assert_eq!(scan(&store).replay_from, None);
    seal(&store);
    drop(store);
    fs::remove_file(file).unwrap();
    let store = Storage::open(&db).unwrap();
    let gone = scan(&store);
    assert!(gone.evidence.activity.iter().all(|&(_, b)| b != i64::MAX));
    assert_eq!(gone.replay_from, None);
}

#[test]
fn unrelated_assistant_cannot_erase_a_stream_on_first_scan_or_v18_receipt_replay() {
    use crate::providers::log_usage::{guarded_file_stamp, guarded_fingerprint};
    let start = 1783864801000_i64;
    let now = DateTime::from_timestamp_millis(start + 10_000).unwrap();
    for case in [
        "parent",
        "request",
        "foreign",
        "unknown",
        "earlier",
        "ambiguous",
    ] {
        let dir = tempdir().unwrap();
        let home = dir.path();
        let db = home.join("usage.db");
        create_databases(home, "a");
        let streaming = json!({"type":"message","timestamp":start,"parentId":"x","requestId":"r",
            "message":{"role":"assistant","provider":"openai-codex","stopReason":"streaming",
                "usage":{"input":900}}});
        let mut answer = message("answer", "2026-07-12T14:00:03Z");
        match case {
            "parent" => answer["parentId"] = json!("y"),
            "request" => {
                answer["parentId"] = json!("x");
                answer["requestId"] = json!("different");
            }
            "foreign" => {
                answer["parentId"] = json!("x");
                answer["message"]["provider"] = json!("anthropic");
            }
            "unknown" => {}
            "earlier" => {
                answer["parentId"] = json!("x");
                answer["timestamp"] = json!(start - 1);
            }
            "ambiguous" => {
                answer["parentId"] = json!("x");
                answer["message"]["parent_id"] = json!("y");
            }
            _ => unreachable!(),
        }
        write_session(home, "parent.jsonl", &[streaming, answer]);
        let check = |store: &Storage| {
            let usage = retain_home(store, home, now, Some("a"), None).unwrap();
            assert!(!usage.evidence.complete, "{case}");
            assert!(
                usage.evidence.activity.contains(&(start, i64::MAX)),
                "{case}"
            );
            assert!(usage.evidence.links.is_empty());
            assert_eq!(
                usage.events.iter().map(|e| e.total).sum::<u64>(),
                if case == "foreign" { 0 } else { 180 }
            );
        };
        let store = Storage::open(&db).unwrap();
        check(&store);
        let path = home
            .join("agent/sessions/parent.jsonl")
            .canonicalize()
            .unwrap();
        let file = fs::File::open(&path).unwrap();
        let fp = guarded_fingerprint(&file).unwrap();
        let stamp = guarded_file_stamp(&file, fp).unwrap();
        let owner = crate::hashing::sha256_hex(crate::hashing::sha256_hex(b"a").as_bytes());
        store
            .publish_omp_log(
                &path,
                &owner,
                18,
                (fp.size, fp.modified_nanos),
                &stamp,
                &json!({"schema_version":18,"identity_hash":owner,"events":[]}).to_string(),
                "{}",
            )
            .unwrap();
        check(&store);
        drop(store);
        check(&Storage::open(&db).unwrap());
    }
}

#[test]
fn concurrent_streams_keep_distinct_starts_and_finish_in_either_order() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let store = Storage::open(&home.join("usage.db")).unwrap();
    let start = 1783864800000_i64;
    let now = DateTime::from_timestamp_millis(start + 10_000).unwrap();
    let stream = |parent: &str, at: i64| {
        json!({"type":"message","parentId":parent,"timestamp":at,
        "message":{"role":"assistant","provider":"openai-codex","stopReason":"streaming"}})
    };
    let mut rows = vec![stream("one", start), stream("two", start + 1000)];
    let scan = |rows: &[serde_json::Value]| {
        write_session(home, "parent.jsonl", rows);
        let mut usage = retain_home(&store, home, now, Some("a"), None).unwrap();
        usage.evidence.activity.sort_unstable();
        usage.evidence.activity
    };
    assert_eq!(scan(&rows), [(start, i64::MAX), (start + 1000, i64::MAX)]);
    let mut second = message("reply-two", "2026-07-12T14:00:02Z");
    second["parentId"] = json!("two");
    rows.push(second);
    assert_eq!(
        scan(&rows),
        [(start, i64::MAX), (start + 1000, start + 2000)]
    );
    let mut first = message("reply-one", "2026-07-12T14:00:03Z");
    first["parentId"] = json!("one");
    rows.push(first);
    assert_eq!(
        scan(&rows),
        [(start, start + 3000), (start + 1000, start + 2000)]
    );
}

#[test]
fn contradictory_response_copies_never_regain_a_completion_proof() {
    let start = 1783864800000_i64;
    let end = start + 3000;
    let now = DateTime::from_timestamp_millis(end + 1000).unwrap();
    let pair = |user: &str, at: i64| {
        let question = json!({"type":"message","id":user,"timestamp":at,
            "message":{"role":"user","provider":"openai-codex"}});
        let mut answer = message("answer", "2026-07-12T14:00:03Z");
        answer["parentId"] = json!(user);
        answer["message"]["responseId"] = json!("shared-response");
        [question, answer]
    };
    for (other_id, other_start) in [("other", start), ("original", start + 1000)] {
        for reverse in [false, true] {
            let dir = tempdir().unwrap();
            let home = dir.path();
            create_databases(home, "a");
            let db = home.join("usage.db");
            let (left, right) = if reverse {
                ("zz.jsonl", "parent.jsonl")
            } else {
                ("parent.jsonl", "zz.jsonl")
            };
            write_session(home, left, &pair("original", start));
            write_session(home, right, &pair(other_id, other_start));
            let check = |storage: &Storage| {
                let usage = retain_home(storage, home, now, Some("a"), None).unwrap();
                assert_eq!(usage.events.len(), 1);
                assert_eq!(usage.events[0].total, 180);
                assert_eq!(usage.evidence.activity, [(start, end)]);
                assert!(usage.evidence.complete);
                assert_eq!(usage.evidence.conflicts, [(start, end)]);
                assert!(usage.evidence.links.is_empty());
            };
            let storage = Storage::open(&db).unwrap();
            check(&storage);
            check(&storage);
            drop(storage);
            fs::remove_file(home.join("agent/sessions").join(right)).unwrap();
            let mut corrected = pair("original", start);
            corrected[1]["id"] = json!("copied");
            write_session(home, left, &corrected);
            let storage = Storage::open(&db).unwrap();
            check(&storage);
            fs::remove_file(home.join("agent/sessions").join(left)).unwrap();
            check(&storage);
        }
    }
}

#[test]
fn inherited_response_and_stripped_copy_cannot_retract_the_original_start() {
    let start = 1783864800000_i64;
    let now = DateTime::from_timestamp_millis(start + 4000).unwrap();
    let user = json!({"type":"message","id":"question","timestamp":start,
        "message":{"role":"user","provider":"openai-codex"}});
    let mut answer = message("answer", "2026-07-12T14:00:03Z");
    answer["message"]["responseId"] = json!("original");
    answer["parentId"] = json!("question");
    for first in [true, false] {
        let dir = tempdir().unwrap();
        let home = dir.path();
        create_databases(home, "a");
        let (parent, fork) = if first {
            ("a.jsonl", "z.jsonl")
        } else {
            ("z.jsonl", "a.jsonl")
        };
        write_session(home, parent, &[user.clone(), answer.clone()]);
        write_session(home, "parent.jsonl", std::slice::from_ref(&answer));
        let header =
            json!({"type":"session","id":"child","parentSession":"session","timestamp":start+3500});
        fs::write(
            home.join("agent/sessions").join(fork),
            format!("{header}\n{user}\n{answer}"),
        )
        .unwrap();
        let storage = Storage::open(&home.join("usage.db")).unwrap();
        let usage = retain_home(&storage, home, now, Some("a"), None).unwrap();
        assert_eq!(usage.events.len(), 1);
        assert_eq!(usage.evidence.activity, [(start, start + 3000)]);
        assert!(usage.evidence.complete);
        assert_eq!(usage.evidence.links.len(), 1);
    }
}

fn metered_copy(input: u64, tier: &str) -> serde_json::Value {
    json!({
        "type":"message","id":"entry","timestamp":1783864800000_i64,
        "message":{"role":"assistant","provider":"openai-codex","model":"gpt-6-sol",
            "responseId":"same-response","serviceTier":tier,
            "usage":{"input":input,"output":10,"cacheRead":30,"cacheWrite":20,"totalTokens":input+60}}
    })
}

#[test]
fn independent_same_session_metering_conflicts_stay_partial_in_either_order() {
    use crate::providers::daily_usage::DailyUsageAccumulator;
    let at = 1783864800000_i64;
    let now = DateTime::from_timestamp_millis(at + 1000).unwrap();
    let original = metered_copy(100_000, "standard");
    let mut split = original.clone();
    split["message"]["usage"]["input"] = json!(99_990);
    split["message"]["usage"]["cacheRead"] = json!(40);
    let mut total = original.clone();
    total["message"]["usage"]["totalTokens"] = json!(200_060);
    let mut duration = original.clone();
    duration["message"]["usage"]["cacheWrite12h"] = json!(20);
    let mut contradictory_tier = metered_copy(100_000, "priority");
    contradictory_tier["message"]["service_tier"] = json!("default");
    let invalid_tier = metered_copy(100_000, "unrecognized");
    let mut memory = original["message"].clone();
    memory["id"] = json!("entry");
    memory["type"] = json!("model_usage");
    memory["purpose"] = json!("memory");
    memory["timestamp"] = json!(at);
    let mut pricing = crate::pricing::test_bundled_pricing();
    for (alternate, expected) in [
        (metered_copy(200_000, "standard"), 200_060),
        (metered_copy(100_000, "priority"), 100_060),
        (contradictory_tier, 100_060),
        (invalid_tier, 100_060),
        (split, 100_060),
        (total, 200_060),
        (duration, 100_060),
        (memory, 100_060),
    ] {
        for reverse in [false, true] {
            let dir = tempdir().unwrap();
            let home = dir.path();
            create_databases(home, "a");
            let db = home.join("local.db");
            let (a, b) = if reverse {
                (&alternate, &original)
            } else {
                (&original, &alternate)
            };
            write_session(home, "parent.jsonl", std::slice::from_ref(a));
            write_session(home, "second.jsonl", std::slice::from_ref(b));
            let mut check = |storage: &Storage| {
                let usage = retain_home(storage, home, now, Some("a"), None).unwrap();
                assert!(usage.evidence.complete);
                assert_eq!(usage.evidence.conflicts, [(at, at)]);
                assert_eq!(usage.evidence.activity, [(at, at)]);
                assert!(usage.evidence.links.is_empty());
                for credits in [false, true] {
                    pricing.codex_credit_mode = credits;
                    let mut daily = DailyUsageAccumulator::default();
                    let mut amounts = Vec::new();
                    usage.aggregate_into(
                        now,
                        &pricing,
                        None,
                        None,
                        &mut daily,
                        &mut DailyUsageAccumulator::default(),
                        &mut DailyUsageAccumulator::default(),
                        |_, _, tokens, cost, _, _| amounts.push((tokens, cost)),
                    );
                    assert_eq!(amounts, [(expected, None)]);
                    let period = daily.build(now, "test").last_30_days.unwrap();
                    assert_eq!(period.tokens, expected);
                    assert!(!period.estimate_complete);
                }
            };
            let store = Storage::open(&db).unwrap();
            check(&store);
            check(&store);
            drop(store);
            fs::remove_dir_all(home.join("agent/sessions")).unwrap();
            check(&Storage::open(&db).unwrap());
        }
    }
}

#[test]
fn a_single_journal_can_correct_its_own_amount_instead_of_creating_a_second_copy() {
    use crate::providers::daily_usage::DailyUsageAccumulator;
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("local.db");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let pricing = crate::pricing::test_bundled_pricing();
    let check = |expected| {
        let store = Storage::open(&db).unwrap();
        let usage = retain_home(&store, home, now, Some("a"), None).unwrap();
        assert!(usage.evidence.complete);
        assert!(usage.evidence.conflicts.is_empty());
        let mut daily = DailyUsageAccumulator::default();
        let mut amounts = Vec::new();
        usage.aggregate_into(
            now,
            &pricing,
            None,
            None,
            &mut daily,
            &mut DailyUsageAccumulator::default(),
            &mut DailyUsageAccumulator::default(),
            |_, _, tokens, cost, _, _| amounts.push((tokens, cost)),
        );
        assert_eq!(amounts.len(), 1);
        assert_eq!(amounts[0].0, expected);
        assert!(
            daily
                .build(now, "test")
                .last_30_days
                .unwrap()
                .estimate_complete
        );
        amounts[0].1.unwrap()
    };
    write_session(home, "parent.jsonl", &[metered_copy(200_000, "priority")]);
    let first = check(200_060);
    write_session(home, "parent.jsonl", &[metered_copy(10_000, "standard")]);
    let corrected = check(10_060);
    assert!(corrected > 0.0 && corrected < first);
    fs::remove_file(home.join("agent/sessions/parent.jsonl")).unwrap();
    assert_eq!(check(10_060), corrected);
}

#[test]
fn entry_keys_distinguish_same_snapshot_copies_from_a_later_correction() {
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let entry = |input| {
        let mut row = metered_copy(input, "standard");
        row["message"].as_object_mut().unwrap().remove("responseId");
        row
    };
    for reverse in [false, true] {
        let dir = tempdir().unwrap();
        let home = dir.path();
        create_databases(home, "a");
        let db = home.join("local.db");
        for input in [200_000, 100_000] {
            write_session(home, "parent.jsonl", &[entry(input)]);
            let usage =
                retain_home(&Storage::open(&db).unwrap(), home, now, Some("a"), None).unwrap();
            assert_eq!(usage.events[0].input, input);
            assert!(!usage.events[0].pricing_conflict);
            assert!(usage.evidence.conflicts.is_empty());
        }
        let mut rows = [entry(100_000), entry(200_000)];
        if reverse {
            rows.reverse();
        }
        write_session(home, "parent.jsonl", &rows);
        let check = |store: &Storage| {
            let usage = retain_home(store, home, now, Some("a"), None).unwrap();
            assert_eq!(usage.events.len(), 1);
            assert_eq!(usage.events[0].input, 200_000);
            assert!(usage.events[0].pricing_conflict);
            assert_eq!(usage.evidence.conflicts, [(1783864800000, 1783864800000)]);
        };
        let store = Storage::open(&db).unwrap();
        check(&store);
        check(&store);
        drop(store);
        check(&Storage::open(&db).unwrap());
    }
}

#[test]
fn duplicate_endpoints_veto_the_full_interval_even_when_the_selected_bill_ends_first() {
    let first = 1783864800000_i64;
    let last = first + 8 * 86_400_000;
    let now = DateTime::from_timestamp_millis(last + 1000).unwrap();
    for reverse in [false, true] {
        let dir = tempdir().unwrap();
        let home = dir.path();
        create_databases(home, "a");
        let db = home.join("local.db");
        let mut old = metered_copy(200_000, "standard");
        old["message"]["timestamp"] = json!(first - 500);
        let mut later = metered_copy(100_000, "standard");
        later["timestamp"] = json!(last);
        let (a, b) = if reverse { (later, old) } else { (old, later) };
        write_session(home, "parent.jsonl", &[a]);
        write_session(home, "other.jsonl", &[b]);
        for _ in 0..2 {
            let store = Storage::open(&db).unwrap();
            let usage = retain_home(&store, home, now, Some("a"), None).unwrap();
            assert!(usage.evidence.complete);
            assert_eq!(usage.evidence.conflicts, [(first - 500, last)]);
            assert_eq!(usage.events.len(), 1);
        }
    }
}

#[test]
fn uncertain_times_do_not_anchor_a_permanent_conflict_to_a_guessed_instant() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let now = Utc.with_ymd_and_hms(2026, 7, 12, 15, 0, 0).unwrap();
    let store = Storage::open(&home.join("local.db")).unwrap();
    let mut unverified = metered_copy(100_000, "standard");
    unverified["timestamp"] = json!("2026-07-12T14:00:00");
    write_session(home, "parent.jsonl", &[unverified]);
    write_session(home, "other.jsonl", &[metered_copy(200_000, "standard")]);
    let usage = retain_home(&store, home, now, Some("a"), None).unwrap();
    assert!(!usage.evidence.complete);
    assert!(usage.evidence.conflicts.is_empty());
}

#[test]
fn only_a_stable_dated_damaged_receipt_localizes_the_outage() {
    use super::super::STALE_OPEN_MS;
    use std::time::{Duration, UNIX_EPOCH};

    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("local.db");
    let at = 1_783_864_800_000_i64;
    let path = home.join("agent/sessions/damage.jsonl");
    let write = |content: &[u8], mtime: i64| {
        fs::write(&path, content).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(mtime as u64))
            .unwrap();
    };
    let scan = |ms| {
        let storage = Storage::open(&db).unwrap();
        retain_home(
            &storage,
            home,
            DateTime::from_timestamp_millis(ms).unwrap(),
            Some("a"),
            None,
        )
        .unwrap()
        .evidence
    };
    let damaged = |end| {
        format!(
            "{{\"type\":\"session\",\"id\":\"s\"}}\n{}\n\0\0\n{}\n",
            json!({"type":"message","id":"q","timestamp":at,"message":{"role":"user"}}),
            json!({"type":"label","timestamp":end}),
        )
    };
    let old = at + 100;
    let now = old + STALE_OPEN_MS + 10_000;
    write(damaged(old).as_bytes(), old);
    assert!(!scan(now).complete);
    assert!(!scan(old + STALE_OPEN_MS).complete);
    let warm = scan(now);
    assert!(warm.complete);
    assert_eq!(warm.conflicts, [(at, old)]);
    assert!(warm.activity.contains(&(at, old)));
    assert!(!warm.activity.iter().any(|&(_, end)| end == i64::MAX));

    write(damaged(old + 1).as_bytes(), old);
    assert!(!scan(now).complete);
    assert_eq!(scan(now).conflicts, [(at, old + 1)]);
    let recent_mtime = damaged(old);
    let recent_entry = damaged(now);
    for (content, modified) in [
        (recent_mtime.as_bytes(), now),
        (recent_entry.as_bytes(), old),
        (b"{\"type\":\"session\",\"id\":\"s\"}\n\0".as_slice(), old),
        (b"\xff".as_slice(), old),
    ] {
        write(content, modified);
        for _ in 0..2 {
            assert!(!scan(now).complete);
        }
    }
}

#[test]
fn guessed_local_times_never_certify_damage_or_hide_real_activity() {
    use super::super::STALE_OPEN_MS;
    use crate::providers::log_usage::{guarded_file_stamp, guarded_fingerprint, JournalSummary};
    use std::time::{Duration, UNIX_EPOCH};

    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("usage.db");
    let at = 1_783_864_800_000_i64;
    let now = DateTime::from_timestamp_millis(at + STALE_OPEN_MS + 10_000).unwrap();
    let scan = || retain_home(&Storage::open(&db).unwrap(), home, now, Some("a"), None).unwrap();
    let question = json!({"type":"message","id":"q","timestamp":"2026-07-12T14:00:01",
        "message":{"role":"user","provider":"openai-codex"}});
    let mut rows = vec![question];
    let check = || {
        let usage = scan();
        assert!(!usage.evidence.complete);
        assert!(usage.evidence.conflicts.is_empty());
        assert!(usage.evidence.activity.contains(&(at, at)));
        assert!(usage.evidence.activity.contains(&(at + 1000, i64::MAX)));
        usage
    };
    for mixed in [false, true] {
        if mixed {
            rows.insert(0, message("real", "2026-07-12T14:00:00.500Z"));
        }
        write_session(home, "undated.jsonl", &rows);
        let path = home
            .join("agent/sessions/undated.jsonl")
            .canonicalize()
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis((at + 2000) as u64))
            .unwrap();
        if !mixed {
            // A matching v26 fingerprint can still carry a synthesized UTC
            // clock. Seed a readable envelope to exercise the parser gate.
            let file = fs::File::open(&path).unwrap();
            let fp = guarded_fingerprint(&file).unwrap();
            let owner = crate::hashing::sha256_hex(crate::hashing::sha256_hex(b"a").as_bytes());
            let old = JournalSummary {
                incomplete: true,
                earliest_ms: at + 1000,
                latest_ms: at + 1000,
                activity: vec![(at + 1000, i64::MAX)],
                ..JournalSummary::default()
            };
            Storage::open(&db)
                .unwrap()
                .publish_omp_log(
                    &path,
                    &owner,
                    26,
                    (fp.size, fp.modified_nanos),
                    &guarded_file_stamp(&file, fp).unwrap(),
                    &json!({"schema_version":26,"identity_hash":owner,"events":[]}).to_string(),
                    &serde_json::to_string(&old).unwrap(),
                )
                .unwrap();
        }
        for _ in 0..2 {
            let usage = check();
            if mixed {
                assert!(usage.evidence.activity.contains(&(at + 500, at + 500)));
                assert_eq!(usage.events.len(), 2);
            }
        }
    }
}

#[test]
fn damage_before_a_conflicting_declaration_never_certifies_a_session_clock() {
    use super::super::STALE_OPEN_MS;
    use std::time::{Duration, UNIX_EPOCH};

    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("usage.db");
    let id = "01a277f6-b72b-7000-8000-123456789abc";
    let stem = format!("2026-12-15T04-29-47-179Z_{id}");
    let created = 1_797_308_987_179_i64;
    let project = home.join("agent/sessions/--project--");
    let main = project.join(format!("{stem}.jsonl"));
    let child = project.join(stem).join("worker.jsonl");
    fs::create_dir_all(child.parent().unwrap()).unwrap();
    let write = |path: &std::path::Path, content: &str| {
        fs::write(path, content).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis((created + 100) as u64))
            .unwrap();
    };
    let now = DateTime::from_timestamp_millis(created + 1000 + STALE_OPEN_MS).unwrap();
    let scan = || {
        retain_home(&Storage::open(&db).unwrap(), home, now, Some("a"), None)
            .unwrap()
            .evidence
    };
    let valid = json!({"type":"session","id":id}).to_string();
    let wrong_main = json!({"type":"session","id":"wrong"}).to_string();
    let wrong_child = json!({"type":"session","id":"x","parentSession":"other"}).to_string();
    let linked = json!({"type":"session","id":"x","parentSession":id}).to_string();
    for (main_content, child_content) in [
        (valid.clone(), format!("\0\n{wrong_child}")),
        (format!("\0\n{wrong_main}"), "\0".into()),
        (valid.clone(), format!("{linked}\n\0\n{wrong_child}")),
        (format!("{valid}\n\0\n{wrong_main}"), "\0".into()),
    ] {
        write(&main, &main_content);
        write(&child, &child_content);
        for _ in 0..3 {
            let result = scan();
            assert!(!result.complete);
            assert!(result.conflicts.is_empty());
        }
    }
    write(&main, &valid);
    write(&child, &format!("\0\n{linked}"));
    assert!(!scan().complete);
    let verified = scan();
    assert!(verified.complete);
    assert_eq!(verified.conflicts, [(created, created + 100)]);
}

#[test]
fn stable_headerless_journals_use_only_the_verified_main_and_direct_companion_clock() {
    use super::super::STALE_OPEN_MS;
    use std::time::{Duration, UNIX_EPOCH};

    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let storage = Storage::open(&home.join("usage.db")).unwrap();
    let project = home.join("agent/sessions/--project--");
    let stem = "2026-12-15T04-29-47-179Z_01a277f6-b72b-7000-8000-123456789abc";
    let created = 1_797_308_987_179_i64;
    let main = project.join(format!("{stem}.jsonl"));
    let child = project.join(stem).join("worker.jsonl");
    let write = |path: &std::path::Path, data: &[u8], mtime: i64| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(mtime as u64))
            .unwrap();
    };
    let scan = |ms| {
        retain_home(
            &storage,
            home,
            DateTime::from_timestamp_millis(ms).unwrap(),
            Some("a"),
            None,
        )
        .unwrap()
        .evidence
    };
    let now = created + STALE_OPEN_MS + 500;
    write(&main, &[0; 512], created + 100);
    write(&child, b"{\"type\":\"title\"}\n\0\0", created + 200);
    assert!(!scan(now).complete);
    assert!(!scan(created + 200 + STALE_OPEN_MS).complete);
    let warm = scan(now);
    assert!(warm.complete);
    assert_eq!(warm.conflicts.len(), 2);
    for end in [created + 100, created + 200] {
        assert!(warm.conflicts.contains(&(created, end)));
    }
    assert!(!warm.activity.iter().any(|&(a, _)| a == created));
    assert!(warm.links.is_empty());
    // A new fingerprint must first fail even with the same path and mtime.
    write(&child, b"\0", created + 200);
    assert!(!scan(now).complete);
    assert!(scan(now).complete);
    // The companion receipt stays warm throughout. A readable but
    // contradictory main cannot certify it, nor can an unreadable main.
    let id = stem.split_once('_').unwrap().1;
    let header = |id: &str| json!({"type":"session","id":id}).to_string();
    let wrong = header("01a277f6-b72b-7000-8000-123456789abd");
    for bytes in [wrong.as_bytes(), b"\xff".as_slice()] {
        write(&main, bytes, created + 100);
        for _ in 0..2 {
            let invalid = scan(now);
            assert!(!invalid.complete);
            assert!(invalid.conflicts.is_empty());
        }
    }
    write(&main, header(id).as_bytes(), created + 100);
    assert!(!scan(now).complete);
    let verified = scan(now);
    assert!(verified.complete);
    assert_eq!(verified.conflicts, [(created, created + 200)]);
    // Even a valid, same-sized replacement at the original mtime must
    // establish a fresh main receipt before a child can use its clock.
    let replacement = home.join("replacement");
    write(&replacement, header(id).as_bytes(), created + 100);
    fs::rename(&replacement, &main).unwrap();
    assert!(!scan(now).complete);
    assert!(scan(now).complete);
    fs::remove_file(&main).unwrap();
    assert!(!scan(now).complete);
    assert!(!scan(now).complete);
    write(&main, b"\0", created + 100);
    write(
        &child,
        b"{\"type\":\"session\",\"id\":\"x\",\"parentSession\":\"other\"}\n\0",
        created + 200,
    );
    assert!(!scan(now).complete);
    assert!(!scan(now).complete);
    fs::remove_file(&child).unwrap();
    assert!(scan(now).complete);
    for (name, mtime) in [
        (stem.replace("179Z", "180Z"), created + 100),
        (stem.replace("-7000-", "-4000-"), created + 100),
        (stem.replace("-8000-", "-0000-"), created + 100),
        (stem.replace("04-29", "04-99"), created + 100),
        (format!("{stem}/nested/deeper"), created + 100),
        ("missing-clock".into(), created + 100),
        (stem.to_owned(), created - 1),
        (stem.to_owned(), now),
    ] {
        let path = project.join(format!("{name}.jsonl"));
        write(&path, b"\0\0", mtime);
        for _ in 0..2 {
            assert!(!scan(now).complete, "{name}: {mtime}");
        }
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn v25_receipt_is_reparsed_and_parallel_batch_links_survive_reopen_and_deletion() {
    use crate::providers::log_usage::{guarded_file_stamp, guarded_fingerprint, JournalSummary};

    let dir = tempdir().unwrap();
    let home = dir.path();
    create_databases(home, "a");
    let db = home.join("ledger.db");
    let at = 1_783_864_800_000_i64;
    let now = DateTime::from_timestamp_millis(at + 10_000).unwrap();
    let path = home
        .join("agent/sessions/parent.jsonl")
        .canonicalize()
        .unwrap();
    let scan = || retain_home(&Storage::open(&db).unwrap(), home, now, Some("a"), None).unwrap();
    let mut rows = vec![
        json!({"type":"message","id":"head","timestamp":at,"message":{"role":"user","provider":"openai-codex"}}),
        json!({"type":"message","id":"tail","parentId":"head","timestamp":at+1,"message":{"role":"toolResult"}}),
        json!({"type":"message","id":"parallel","parentId":null,"timestamp":at,
               "message":{"role":"toolResult","provider":"openai-codex"}}),
    ];
    write_session(home, "parent.jsonl", &rows);
    let open = scan().evidence;
    assert!(open.complete);
    assert_eq!(open.links.len(), 3);
    assert_eq!(scan().evidence.links, open.links);
    let mut separate = message("other", "2026-07-12T14:00:01Z");
    separate["parentId"] = json!("parallel");
    rows.push(separate);
    let mut reply = message("answer", "2026-07-12T14:00:02Z");
    reply["message"]["timestamp"] = json!(at);
    reply["parentId"] = json!("tail");
    rows.push(reply);
    write_session(home, "parent.jsonl", &rows);
    {
        let file = fs::File::open(&path).unwrap();
        let fp = guarded_fingerprint(&file).unwrap();
        let owner = crate::hashing::sha256_hex(crate::hashing::sha256_hex(b"a").as_bytes());
        let old = JournalSummary {
            incomplete: true,
            activity: open.activity,
            ..JournalSummary::default()
        };
        Storage::open(&db)
            .unwrap()
            .publish_omp_log(
                &path,
                &owner,
                25,
                (fp.size, fp.modified_nanos),
                &guarded_file_stamp(&file, fp).unwrap(),
                &json!({"schema_version":25,"identity_hash":owner,"events":[]}).to_string(),
                &serde_json::to_string(&old).unwrap(),
            )
            .unwrap();
    }
    let check = || {
        let usage = scan();
        assert!(usage.evidence.complete);
        assert!(usage.evidence.conflicts.is_empty());
        assert_eq!(usage.events.len(), 2);
        assert_eq!(usage.evidence.links.len(), 3);
        for (index, (start, _, digest)) in open.links.iter().enumerate() {
            let end = at + if index == 2 { 1000 } else { 2000 };
            assert!(usage
                .evidence
                .links
                .contains(&(*start, end, digest.clone())));
            assert!(usage.evidence.activity.contains(&(*start, end)));
        }
    };
    check();
    check();
    fs::remove_file(path).unwrap();
    check();
}
