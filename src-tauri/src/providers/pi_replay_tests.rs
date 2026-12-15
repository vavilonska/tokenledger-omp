use super::{parse_line, retain_codex_in, CodexPi, DailyUsageAccumulator};
use crate::{
    models::{ProviderSnapshot, ResetCycleUsage, UsageHistory},
    storage::{
        codex_archive::{checkpoint, Replay},
        Storage,
    },
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use std::{fs, path::Path};
use tempfile::tempdir;

fn cut() -> DateTime<Utc> {
    DateTime::from_timestamp_millis(1_783_864_800_234).unwrap()
}

fn request(id: &str, start: i64, end: i64) -> Value {
    json!({"type":"message", "id":id, "timestamp":end,
        "message":{"role":"assistant", "provider":"openai-codex", "timestamp":start,
            "model":"unpriced", "usage":{"input":5,"totalTokens":5}}})
}

fn auxiliary(id: &str, at: i64) -> Value {
    json!({"type":"model_usage", "id":id, "timestamp":at, "purpose":"memory",
        "provider":"openai-codex", "model":"other", "usage":{"input":10}})
}

fn snapshot(db: &Storage) {
    let snapshot = ProviderSnapshot {
        provider_id: "codex".into(),
        plan: None,
        quotas: Vec::new(),
        value_metrics: Vec::new(),
        status_metrics: Vec::new(),
        notices: Vec::new(),
        usage: UsageHistory::default(),
        warnings: Vec::new(),
        refreshed_at: cut(),
    };
    db.save_snapshot_for_identity(&snapshot, Some("owner"))
        .unwrap();
}

fn archive(db: &Storage, id: &str, end: DateTime<Utc>) {
    let week: ResetCycleUsage = serde_json::from_value(json!({
        "startedAt":end-Duration::weeks(1), "endedAt":end, "scheduledResetAt":end,
        "usage":{"tokens":1,"estimatedCostUsd":3.0,"estimateComplete":true}
    }))
    .unwrap();
    let replay = Replay {
        id,
        pricing: "rates",
        native: &[],
    };
    db.codex_refresh(|tx| {
        checkpoint(tx, &replay, None, end + Duration::days(40), &[week])?;
        Ok(())
    })
    .unwrap();
    assert!(db.archive_valid(id, end).unwrap());
}

fn read_only_ledger(db: &Storage) {
    db.codex_refresh(|tx| {
        tx.execute_batch(
            "CREATE TRIGGER refuse_pi_rejournal BEFORE INSERT ON local_usage_events
            WHEN NEW.provider_id='pi' BEGIN SELECT RAISE(ABORT,'unchanged log was replayed'); END;",
        )?;
        Ok(())
    })
    .unwrap();
}

fn scan(db: &Storage, root: &Path, from: Option<DateTime<Utc>>) -> CodexPi {
    let mut pi = retain_codex_in(db, root, Some("owner"), from).unwrap();
    pi.evidence.activity.sort_unstable();
    pi
}

#[test]
fn pi_receipts_roll_across_months_without_losing_guard_edges_or_long_requests() {
    let dir = tempdir().unwrap();
    let database = dir.path().join("usage.db");
    let mut db = Storage::open(&database).unwrap();
    snapshot(&db);
    let first = cut() - Duration::days(35);
    let old = (first - Duration::days(1)).timestamp_millis();
    let middle = (first + Duration::days(3)).timestamp_millis();
    let edge = cut().timestamp_millis() - 600_000;
    let start = edge - 7_200_000;
    let end = edge + 900_000;
    let now = cut() + Duration::days(40);
    let recent = now.timestamp_millis() - 1000;
    let log = dir.path().join("a.jsonl");
    let fork = dir.path().join("b.jsonl");
    let rows = [
        auxiliary("old", old),
        auxiliary("middle", middle),
        auxiliary("before", edge - 1),
        auxiliary("edge", edge),
        request("long", start, end),
        request("latest", recent, recent),
        auxiliary("summary", recent + 1),
    ];
    fs::write(&log, rows.map(|row| row.to_string()).join("\n")).unwrap();
    fs::write(&fork, request("long", end, end).to_string()).unwrap();
    let cold = scan(&db, dir.path(), None);
    assert!(cold.evidence.complete);
    assert_eq!(cold.evidence.activity.len(), 7);
    assert!(cold.evidence.activity.contains(&(start, end)));
    let other = retain_codex_in(&db, dir.path(), Some("other"), None).unwrap();
    assert!(other.evidence.activity.is_empty());
    read_only_ledger(&db);
    for (watermark, expected) in [(first, 6), (cut(), 4)] {
        archive(&db, "owner", watermark);
        drop(db);
        db = Storage::open(&database).unwrap();
        let pi = scan(&db, dir.path(), Some(watermark));
        assert!(pi.evidence.complete);
        assert!(db.archive_valid("owner", watermark).unwrap());
        assert_eq!(pi.events.len(), expected);
        assert!(!pi.evidence.activity.contains(&(old, old)));
        assert_eq!(
            pi.evidence.activity.contains(&(middle, middle)),
            watermark == first
        );
        let mut daily = DailyUsageAccumulator::default();
        assert!(pi.aggregate_into(now, &crate::pricing::test_bundled_pricing(), &mut daily));
        let day = daily.build(now, "pi").last_30_days.unwrap();
        assert_eq!(day.tokens, 5);
        assert!(!day.estimate_complete);
    }
    fs::remove_file(log).unwrap();
    fs::remove_file(fork).unwrap();
    let retained = scan(&db, dir.path(), Some(cut()));
    assert_eq!(
        retained.evidence.activity,
        [
            (start, end),
            (edge, edge),
            (recent, recent),
            (recent + 1, recent + 1),
        ]
    );
}

#[test]
fn late_pi_start_correction_reopens_the_owner_in_the_same_scan_and_survives_restart() {
    let dir = tempdir().unwrap();
    let database = dir.path().join("usage.db");
    let db = Storage::open(&database).unwrap();
    let old = (cut() - Duration::days(5)).timestamp_millis();
    let guard = cut().timestamp_millis() + 600_000;
    let end = guard + 300_000;
    fs::write(
        dir.path().join("old.jsonl"),
        auxiliary("old", old).to_string(),
    )
    .unwrap();
    scan(&db, dir.path(), None);
    archive(&db, "owner", cut());
    archive(&db, "other", cut());
    let path = dir.path().join("new.jsonl");
    fs::write(&path, request("updated", guard + 1, end).to_string()).unwrap();
    let recent = scan(&db, dir.path(), Some(cut()));
    assert_eq!(recent.evidence.activity, [(guard + 1, end)]);
    assert!(db.archive_valid("owner", cut()).unwrap());
    fs::write(&path, format!("{}\n", request("updated", guard, end))).unwrap();
    let corrected = scan(&db, dir.path(), Some(cut()));
    assert_eq!(corrected.evidence.activity, [(old, old), (guard, end)]);
    assert!(!db.archive_valid("owner", cut()).unwrap());
    assert!(db.archive_valid("other", cut()).unwrap());
    drop(db);
    let reopened = Storage::open(&database).unwrap();
    assert_eq!(
        scan(&reopened, dir.path(), Some(cut())).evidence.activity,
        corrected.evidence.activity
    );
    assert!(reopened.archive_valid("other", cut()).unwrap());
}

#[test]
fn missing_mixed_legacy_cache_recovers_activity_once_and_keeps_other_cards() {
    let dir = tempdir().unwrap();
    let database = dir.path().join("usage.db");
    let db = Storage::open(&database).unwrap();
    snapshot(&db);
    archive(&db, "owner", cut());
    let at = (cut() - Duration::days(2)).timestamp_millis();
    let mut legacy =
        serde_json::to_value(parse_line(&request("old", at, at).to_string()).unwrap()).unwrap();
    for key in ["cache_usage", "pricing_complete", "codex_speed"] {
        legacy.as_object_mut().unwrap().remove(key);
    }
    let mut other = legacy.clone();
    other["card_id"] = json!("claude");
    let envelope = json!({"schema_version":5,"events":[legacy,other]}).to_string();
    let path = dir.path().join("removed.jsonl");
    db.save_log_events("pi", &path, 3, 4, &envelope).unwrap();
    assert!(retain_codex_in(&db, dir.path(), Some("other"), None)
        .unwrap()
        .evidence
        .activity
        .is_empty());
    let recovered = scan(&db, dir.path(), Some(cut()));
    assert_eq!(recovered.evidence.activity, [(at, at)]);
    assert!(!db.archive_valid("owner", cut()).unwrap());
    read_only_ledger(&db);
    drop(db);
    let db = Storage::open(&database).unwrap();
    assert_eq!(scan(&db, dir.path(), None).evidence.activity, [(at, at)]);
    assert_eq!(
        db.load_log_events("pi", &path, 3, 4).unwrap().unwrap(),
        envelope
    );
}

#[test]
fn pending_pi_turn_is_never_a_receipt_and_does_not_hide_an_independent_failure() {
    let dir = tempdir().unwrap();
    let database = dir.path().join("usage.db");
    let db = Storage::open(&database).unwrap();
    let at = cut().timestamp_millis() - 5000;
    let path = dir.path().join("pending.jsonl");
    let broken = dir.path().join("unreadable.jsonl");
    let pending = json!({"type":"message", "id":"turn", "timestamp":at,
        "message":{"role":"assistant", "provider":"openai-codex", "stopReason":"pending"}});
    archive(&db, "owner", cut());
    fs::write(&path, pending.to_string()).unwrap();
    let open = scan(&db, dir.path(), Some(cut()));
    assert!(open.evidence.complete);
    assert_eq!(open.evidence.activity, [(at, i64::MAX)]);
    assert!(open.events.is_empty());
    assert!(!db.archive_valid("owner", cut()).unwrap());
    archive(&db, "owner", cut());
    drop(db);
    let db = Storage::open(&database).unwrap();
    fs::write(&broken, [0xff]).unwrap();
    let mixed = scan(&db, dir.path(), Some(cut()));
    assert!(!mixed.evidence.complete);
    assert_eq!(mixed.evidence.activity, [(at, i64::MAX)]);
    assert!(db.archive_valid("owner", cut()).unwrap());
    fs::remove_file(broken).unwrap();
    fs::write(path, request("turn", at, at + 1000).to_string()).unwrap();
    let closed = scan(&db, dir.path(), Some(cut()));
    assert!(closed.evidence.complete);
    assert_eq!(closed.evidence.activity, [(at, at + 1000)]);
    assert!(!db.archive_valid("owner", cut()).unwrap());
}
