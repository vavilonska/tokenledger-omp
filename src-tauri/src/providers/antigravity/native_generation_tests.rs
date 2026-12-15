use rusqlite::{params, Connection};
use std::fs;

use super::{
    tests::{line, transcript_path, write_transcript, OTHER_SESSION, SESSION, TIME},
    *,
};

fn varint(mut value: u64, buf: &mut Vec<u8>) {
    loop {
        let byte = (value & 127) as u8;
        value >>= 7;
        buf.push(if value == 0 { byte } else { byte | 128 });
        if value == 0 {
            break;
        }
    }
}

fn number(buf: &mut Vec<u8>, field: u64, value: u64) {
    varint(field << 3, buf);
    varint(value, buf);
}

fn bytes(buf: &mut Vec<u8>, field: u64, value: &[u8]) {
    varint(field << 3 | 2, buf);
    varint(value.len() as u64, buf);
    buf.extend_from_slice(value);
}

fn conversation(home: &Path, root: &str, session: &str) -> (PathBuf, Connection) {
    let path = home
        .join(".gemini")
        .join(root)
        .join("conversations")
        .join(format!("{session}.db"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE trajectory_meta (cascade_id TEXT);
         CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER,
                             metadata BLOB, step_payload BLOB);
         CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB, size INTEGER);",
    )
    .unwrap();
    conn.execute("INSERT INTO trajectory_meta VALUES (?1)", [session])
        .unwrap();
    (path, conn)
}

fn step(conn: &Connection, index: u64, status: i64, time_offset: i64) {
    let mut created_at = Vec::new();
    let seconds = DateTime::parse_from_rfc3339(TIME).unwrap().timestamp() + time_offset;
    number(&mut created_at, 1, seconds as u64);
    number(&mut created_at, 2, 988_000_000); // The transcript exports whole seconds.
    let mut metadata = Vec::new();
    bytes(&mut metadata, 1, &created_at);
    conn.execute(
        "INSERT INTO steps VALUES (?1, 15, ?2, ?3, x'FF')",
        params![i64::try_from(index).unwrap(), status, metadata],
    )
    .unwrap();
}

fn generation(conn: &Connection, index: u64, refs: &[u64], model: &str, counts: [u64; 3]) {
    let mut usage = Vec::new();
    for (field, count) in [2, 5, 3].into_iter().zip(counts) {
        if count != 0 {
            number(&mut usage, field, count);
        }
    }
    let mut chat_model = Vec::new();
    // These are opaque invalid protobuf payloads by design: parsing any of them as nested
    // metadata would break recovery. The declared usage and model fields remain well-formed.
    bytes(&mut chat_model, 1, &[0xff; 16_000]);
    bytes(&mut chat_model, 2, b"claude-ignored-prompt");
    bytes(&mut chat_model, 4, &usage);
    bytes(&mut chat_model, 19, model.as_bytes());
    bytes(&mut chat_model, 21, b"Not an authoritative model ID");
    let mut packed = Vec::new();
    for &index in refs {
        varint(index, &mut packed);
    }
    let mut metadata = Vec::new();
    bytes(&mut metadata, 2, &packed);
    bytes(&mut metadata, 3, &[0xff; 8]);
    bytes(&mut metadata, 1, &chat_model);
    let index = i64::try_from(index).unwrap();
    let size = i64::try_from(metadata.len()).unwrap();
    conn.execute(
        "INSERT INTO gen_metadata VALUES (?1, ?2, ?3)",
        params![index, metadata, size],
    )
    .unwrap();
}

#[test]
fn upgrades_journaled_steps_even_without_transcript_and_keeps_model_on_reopen() {
    // Include characters that must never be interpreted as SQLite URI syntax.
    let temp = tempfile::Builder::new()
        .prefix("agy # %")
        .tempdir()
        .unwrap();
    let canonical = fs::canonicalize(temp.path()).unwrap();
    let home = canonical.as_path();
    let db = home.join("ledger.sqlite");
    let storage = Storage::open(&db).unwrap();
    write_transcript(home, "antigravity", SESSION, &line(3, 3, None));
    write_transcript(home, "antigravity-cli", OTHER_SESSION, &line(3, 0, None));
    let prior = scan_home(&storage, Some(home)).unwrap();
    assert_eq!(prior.len(), 2);
    assert!(prior.iter().all(|event| event.model.is_empty()));
    let cache_before = storage
        .recoverable_log_events(PROVIDER_ID, IDENTITY_KEY, PROVIDER_ID)
        .unwrap();
    assert_eq!(cache_before.len(), 2);
    let app_path = transcript_path(home, "antigravity", SESSION);
    let expected = file_receipt(&File::open(&app_path).unwrap(), &(Source::App, SESSION)).unwrap();
    assert!(cache_before
        .iter()
        .any(|(key, receipt)| key == &expected && receipt == RECEIPT));
    fs::remove_file(transcript_path(home, "antigravity-cli", OTHER_SESSION)).unwrap();

    let (app_db, app) = conversation(home, "antigravity", SESSION);
    step(&app, 3, 3, 0);
    generation(
        &app,
        99,
        &[3, 141, 142],
        "claude-opus-4-6-thinking",
        [2, 11, 3],
    );
    drop(app);
    let (cli_db, cli) = conversation(home, "antigravity-cli", OTHER_SESSION);
    step(&cli, 3, 3, 0);
    generation(&cli, 0, &[3], "gemini-4-neon", [2, 11, 0]);
    drop(cli);
    let recovered = scan_home(&storage, Some(home)).unwrap();
    assert_eq!(recovered.len(), 2);
    assert!(recovered
        .iter()
        .any(|event| event.model == "claude-opus-4-6-thinking" && event.total == 16));
    assert!(recovered
        .iter()
        .any(|event| event.model == "gemini-4-neon" && event.total == 13));
    let cache_after = storage
        .recoverable_log_events(PROVIDER_ID, IDENTITY_KEY, PROVIDER_ID)
        .unwrap();
    assert_eq!(cache_after, [(expected, RECEIPT.into())]);

    // A later authoritative transcript can replace a producer-derived label, not the event.
    write_transcript(
        home,
        "antigravity-ide",
        SESSION,
        &line(3, 3, Some("claude-opus-4-7")),
    );
    let corrected = scan_home(&storage, Some(home)).unwrap();
    assert_eq!(corrected.len(), 2);
    assert!(corrected
        .iter()
        .any(|event| event.model == "claude-opus-4-7" && event.total == 16));
    drop(storage);
    fs::remove_file(app_db).unwrap();
    fs::remove_file(cli_db).unwrap();
    fs::remove_dir_all(home.join(".gemini")).unwrap();
    let storage = Storage::open(&db).unwrap();
    let retained = scan_home(&storage, Some(home)).unwrap();
    assert_eq!(retained.len(), 2);
    assert!(retained
        .iter()
        .any(|event| event.model == "claude-opus-4-7" && event.total == 16));
    assert!(retained
        .iter()
        .any(|event| event.model == "gemini-4-neon" && event.total == 13));
}

#[test]
fn later_competition_revokes_inferred_pricing_until_an_explicit_transcript_wins() {
    for cross_root in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        let db = home.join("ledger.sqlite");
        let storage = Storage::open(&db).unwrap();
        write_transcript(&home, "antigravity", SESSION, &line(1, 3, None));
        let (original, conn) = conversation(&home, "antigravity", SESSION);
        step(&conn, 1, 3, 0);
        generation(&conn, 1, &[1], "gemini-4-neon", [2, 11, 3]);
        drop(conn);
        let check = |storage: &Storage, expected: &str| {
            let (events, partial) = scan_at(storage, Some(&home)).unwrap();
            assert!(!partial);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].total, 16);
            assert_eq!(events[0].model, expected);
        };
        check(&storage, "gemini-4-neon");
        let (path, conn) = if cross_root {
            let (path, conn) = conversation(&home, "antigravity-ide", SESSION);
            step(&conn, 1, 3, 0);
            (path, conn)
        } else {
            (original.clone(), Connection::open(&original).unwrap())
        };
        generation(&conn, 2, &[1], "claude-opus-4-7", [2, 11, 3]);
        drop(conn);
        check(&storage, "");
        drop(storage);
        if cross_root {
            fs::remove_file(path).unwrap();
        } else {
            Connection::open(path)
                .unwrap()
                .execute("DELETE FROM gen_metadata WHERE idx=2", [])
                .unwrap();
        }
        let storage = Storage::open(&db).unwrap();
        write_transcript(&home, "antigravity-cli", SESSION, &line(1, 3, None));
        check(&storage, "");
        fs::remove_file(original).unwrap();
        check(&storage, "");
        write_transcript(
            &home,
            "antigravity-cli",
            SESSION,
            &line(1, 3, Some("gemini-4-hydrogen")),
        );
        check(&storage, "gemini-4-hydrogen");
    }
}

#[test]
fn unavailable_database_is_not_a_conflict_but_a_later_contradiction_is() {
    let temp = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(temp.path()).unwrap();
    let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
    write_transcript(&home, "antigravity", SESSION, &line(1, 3, None));
    let (path, conn) = conversation(&home, "antigravity", SESSION);
    step(&conn, 1, 3, 0);
    generation(&conn, 1, &[1], "gemini-4-neon", [2, 11, 3]);
    drop(conn);
    assert_eq!(
        scan_home(&storage, Some(&home)).unwrap()[0].model,
        "gemini-4-neon"
    );
    fs::write(path.with_extension("db-wal"), b"busy").unwrap();
    let (events, partial) = scan_at(&storage, Some(&home)).unwrap();
    assert!(!partial);
    assert!(!events[0].pricing_complete);
    assert_eq!(events[0].model, "gemini-4-neon");
    fs::remove_file(path.with_extension("db-wal")).unwrap();
    fs::remove_file(path).unwrap();
    let retained = scan_home(&storage, Some(&home)).unwrap();
    assert_eq!(retained[0].model, "gemini-4-neon");
    assert!(retained[0].pricing_complete);
    let (copy, conn) = conversation(&home, "antigravity-cli", SESSION);
    step(&conn, 1, 3, 0);
    generation(&conn, 1, &[1], "claude-opus-4-7", [2, 11, 3]);
    drop(conn);
    assert!(scan_home(&storage, Some(&home)).unwrap()[0]
        .model
        .is_empty());
    fs::remove_file(copy).unwrap();
    assert!(scan_home(&storage, Some(&home)).unwrap()[0]
        .model
        .is_empty());
}

#[test]
fn old_generation_conflict_does_not_taint_independent_recent_usage() {
    let temp = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(temp.path()).unwrap();
    let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
    write_transcript(&home, "antigravity", SESSION, &line(1, 3, None));
    let (_, conn) = conversation(&home, "antigravity", SESSION);
    step(&conn, 1, 3, 0);
    generation(&conn, 1, &[1], "gemini-4-neon", [2, 11, 3]);
    generation(&conn, 2, &[1], "claude-opus-4-7", [2, 11, 3]);
    drop(conn);
    let recent = line(2, 8, Some("gemini-4-neon")).replace(TIME, "2026-09-01T10:00:00Z");
    write_transcript(&home, "antigravity-ide", OTHER_SESSION, &recent);
    for removed in [false, true] {
        if removed {
            fs::remove_dir_all(home.join(".gemini")).unwrap();
        }
        let (events, partial) = scan_at(&storage, Some(&home)).unwrap();
        assert!(!partial);
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .any(|event| event.total == 16 && event.model.is_empty()));
        assert!(events.iter().any(|event| event.total == 21
            && event.model == "gemini-4-neon"
            && event.pricing_complete));
    }
}

#[test]
fn new_cli_step_and_deferred_app_rechecks_share_128_database_budget_across_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(temp.path()).unwrap();
    let ledger = home.join("ledger.sqlite");
    let storage = Storage::open(&ledger).unwrap();
    let mut observed = Vec::new();
    let mut paths = Vec::new();
    for index in 1..=128 {
        let id = format!("00000000-abcd-1234-abcd-{index:012x}");
        let (path, conn) = conversation(&home, "antigravity", &id);
        paths.push(path);
        step(&conn, 1, 3, 0);
        generation(&conn, 1, &[1], "gemini-4-neon", [2, 11, index]);
        parse_jsonl(
            &mut line(1, index, None).as_bytes(),
            session_digest(&id).unwrap(),
            Source::App,
            &mut observed,
            MAX_EVENTS,
        )
        .unwrap();
    }
    record_events(&storage, &observed).unwrap();
    let initial = scan_home(&storage, Some(&home)).unwrap();
    assert_eq!(initial.len(), 128);
    assert!(initial.iter().all(|event| event.model == "gemini-4-neon"));

    write_transcript(&home, "antigravity-cli", SESSION, &line(1, 999, None));
    let (_, cli) = conversation(&home, "antigravity-cli", SESSION);
    step(&cli, 1, 3, 0);
    generation(&cli, 1, &[1], "claude-opus-4-7", [2, 11, 999]);
    drop(cli);
    let (events, partial) = scan_at(&storage, Some(&home)).unwrap();
    assert!(!partial);
    assert_eq!(events.len(), 129);
    assert!(events.iter().any(|event| event.total == 1012
        && event.model == "claude-opus-4-7"
        && event.pricing_complete));
    let mut deferred = events.iter().filter(|event| !event.pricing_complete);
    let skipped = deferred.next().unwrap();
    assert!(deferred.next().is_none());
    assert_eq!(skipped.model, "gemini-4-neon");
    let output = skipped.total - 13;
    let conn = Connection::open(&paths[output as usize - 1]).unwrap();
    generation(&conn, 2, &[1], "claude-opus-4-7", [2, 11, output]);
    drop(conn);
    drop(storage);
    let storage = Storage::open(&ledger).unwrap();
    let (next, partial) = scan_at(&storage, Some(&home)).unwrap();
    assert!(!partial);
    assert!(next
        .iter()
        .any(|event| event.total == skipped.total && event.model.is_empty()));
    assert!(next
        .iter()
        .any(|event| event.total != skipped.total && !event.pricing_complete));

    // Reuse the 128 databases against a new, unresolved journal. The last
    // session in digest order now has two copies but only one slot left.
    Connection::open(&paths[output as usize - 1])
        .unwrap()
        .execute("DELETE FROM gen_metadata WHERE idx=2", [])
        .unwrap();
    fs::remove_file(transcript_path(&home, "antigravity-cli", SESSION)).unwrap();
    let storage = Storage::open(&home.join("boundary.sqlite")).unwrap();
    record_events(&storage, &observed).unwrap();
    let last = observed
        .iter()
        .enumerate()
        .max_by_key(|(_, entry)| entry.session)
        .unwrap()
        .0;
    let name = paths[last].file_stem().unwrap().to_str().unwrap();
    let (other_path, other) = conversation(&home, "antigravity-ide", name);
    step(&other, 1, 3, 0);
    let last_output = last as u64 + 1;
    generation(&other, 1, &[1], "claude-opus-4-7", [2, 11, last_output]);
    drop(other);
    // No optimistic backfill on the first pass. The next pass sees the
    // competition, and removing the competing file must not revive the model.
    for pass in 0..3 {
        if pass == 2 {
            fs::remove_file(&other_path).unwrap();
        }
        let (events, partial) = scan_at(&storage, Some(&home)).unwrap();
        assert!(!partial);
        assert_eq!(events.len(), 128);
        for event in events {
            assert_eq!(event.model.is_empty(), event.total == last_output + 13);
        }
    }
}

#[test]
fn does_not_guess_on_wrong_step_time_usage_placeholder_or_competing_generations() {
    let temp = tempfile::tempdir().unwrap();
    let canonical = fs::canonicalize(temp.path()).unwrap();
    let home = canonical.as_path();
    let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
    let text = (1..=8)
        .map(|index| line(index, index, (index == 8).then_some("gemini-4-neon")))
        .collect::<Vec<_>>()
        .join("\n");
    write_transcript(home, "antigravity", SESSION, &text);
    let (_, conn) = conversation(home, "antigravity", SESSION);
    for index in 1..=8 {
        step(
            &conn,
            index,
            if index == 2 { 2 } else { 3 },
            i64::from(index == 3),
        );
    }
    let model = "claude-opus-4-6-thinking";
    generation(&conn, 1, &[99], model, [2, 11, 1]); // Same gen idx is not evidence.
    generation(&conn, 2, &[2], model, [2, 11, 2]); // Not completed.
    generation(&conn, 3, &[3], model, [2, 11, 3]); // Different time.
    generation(&conn, 4, &[4], model, [5, 8, 4]); // Same total, different buckets.
    generation(&conn, 5, &[5], "gemini-pro-default", [2, 11, 5]);
    generation(&conn, 6, &[6], model, [2, 11, 6]);
    generation(&conn, 66, &[6], model, [2, 11, 6]); // Even two identical candidates are ambiguous.
    generation(&conn, 7, &[7], model, [2, 11, 7]);
    generation(&conn, 8, &[8], model, [2, 11, 8]); // Known transcript model must be retained.
    drop(conn);
    let events = scan_home(&storage, Some(home)).unwrap();
    assert_eq!(events.len(), 8);
    for event in events {
        assert_eq!(
            event.model,
            match event.total {
                20 => model,
                21 => "gemini-4-neon",
                _ => "",
            }
        );
    }
}

#[test]
fn skips_live_or_malformed_databases_without_losing_events_and_retries_later() {
    let temp = tempfile::tempdir().unwrap();
    let canonical = fs::canonicalize(temp.path()).unwrap();
    let home = canonical.as_path();
    let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
    write_transcript(home, "antigravity", SESSION, &line(1, 3, None));
    write_transcript(home, "antigravity-cli", OTHER_SESSION, &line(1, 1, None));
    let (path, app) = conversation(home, "antigravity", SESSION);
    step(&app, 1, 3, 0);
    generation(&app, 8, &[1], "gemini-4-neon", [2, 11, 3]);
    app.pragma_update(None, "journal_mode", "wal").unwrap();
    app.execute("UPDATE gen_metadata SET size=size+1", [])
        .unwrap();
    let wal = path.with_extension("db-wal");
    assert!(wal.is_file());
    let (_, broken) = conversation(home, "antigravity-cli", OTHER_SESSION);
    step(&broken, 1, 3, 0);
    broken
        .execute("INSERT INTO gen_metadata VALUES (8, x'1210FF', 3)", [])
        .unwrap();
    drop(broken);
    let events = scan_home(&storage, Some(home)).unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|event| event.model.is_empty()));
    assert!(wal.is_file());
    drop(app);
    assert!(!wal.exists());
    let events = scan_home(&storage, Some(home)).unwrap();
    assert_eq!(events.len(), 2);
    assert!(events
        .iter()
        .any(|event| event.model == "gemini-4-neon" && event.total == 16));
    assert!(events
        .iter()
        .any(|event| event.model.is_empty() && event.total == 14));
}

#[test]
fn invalid_or_duplicate_completed_step_in_a_copy_blocks_backfill_from_the_good_copy() {
    let temp = tempfile::tempdir().unwrap();
    let canonical = fs::canonicalize(temp.path()).unwrap();
    let home = canonical.as_path();
    let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
    write_transcript(home, "antigravity", SESSION, &line(1, 3, None));
    let (_, app) = conversation(home, "antigravity", SESSION);
    step(&app, 1, 3, 0);
    generation(&app, 8, &[1], "gemini-4-neon", [2, 11, 3]);
    drop(app);

    let (ide_path, ide) = conversation(home, "antigravity-ide", SESSION);
    step(&ide, 1, 3, 0);
    ide.execute("UPDATE steps SET metadata = x'0A02FF'", [])
        .unwrap();
    drop(ide);
    let assert_unattributed = || {
        let events = scan_home(&storage, Some(home)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].total, 16);
        assert!(events[0].model.is_empty());
    };
    assert_unattributed();

    let ide = Connection::open(&ide_path).unwrap();
    ide.execute("DELETE FROM steps", []).unwrap();
    step(&ide, 1, 3, 1);
    ide.execute_batch(
        "CREATE TABLE replacement AS SELECT * FROM steps;
         DROP TABLE steps;
         ALTER TABLE replacement RENAME TO steps;
         INSERT INTO steps SELECT * FROM steps;",
    )
    .unwrap();
    drop(ide);
    assert_unattributed();

    let ide = Connection::open(ide_path).unwrap();
    ide.execute("DELETE FROM steps WHERE rowid=2", []).unwrap();
    drop(ide);
    // A valid but different timestamp excludes the copy rather than making the match ambiguous.
    let events = scan_home(&storage, Some(home)).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].total, 16);
    assert_eq!(events[0].model, "gemini-4-neon");
}

#[test]
fn pinned_sqlite_reader_cannot_follow_a_replacement_or_write_to_the_source() {
    let temp = tempfile::tempdir().unwrap();
    let canonical = fs::canonicalize(temp.path()).unwrap();
    let home = canonical.as_path();
    let (path, conn) = conversation(home, "antigravity", SESSION);
    drop(conn);
    let dir = LocalDirectory::open(path.parent().unwrap()).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    let file = dir.file(name).unwrap();
    let size = file.metadata().unwrap().len();
    let original = path.with_extension("held");
    fs::rename(&path, &original).unwrap();
    let (replacement, other) = conversation(home, "antigravity", OTHER_SESSION);
    drop(other);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&replacement, &path).unwrap();
    #[cfg(not(unix))]
    fs::rename(&replacement, &path).unwrap();
    let db = sqlite::open(&file, size).unwrap();
    assert!(db.is_readonly(rusqlite::MAIN_DB).unwrap());
    let session: String = db
        .query_one("SELECT cascade_id FROM trajectory_meta", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(session, SESSION);
    assert!(db.execute("DELETE FROM trajectory_meta", []).is_err());
    assert!(db
        .execute("ATTACH DATABASE ':memory:' AS other", [])
        .is_err());
    drop(db);
    assert!(!path.with_extension("db-journal").exists());
    assert!(!path.with_extension("db-shm").exists());
    assert!(!path.with_extension("db-wal").exists());
    #[cfg(unix)]
    assert!(dir.file(name).is_err());
}

#[test]
fn refuses_spoofed_ownership_computed_columns_and_views_without_backfilling() {
    let temp = tempfile::tempdir().unwrap();
    let canonical = fs::canonicalize(temp.path()).unwrap();
    let home = canonical.as_path();
    let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
    write_transcript(home, "antigravity", SESSION, &line(2, 8, None));
    for sql in [
        "UPDATE trajectory_meta SET cascade_id = 'deadbeef-abcd-1234-abcd-000000000002'",
        "INSERT INTO trajectory_meta SELECT * FROM trajectory_meta",
        "ALTER TABLE trajectory_meta RENAME TO original;
         CREATE VIEW trajectory_meta AS SELECT * FROM original",
        "ALTER TABLE steps RENAME COLUMN status TO phase;
         ALTER TABLE steps ADD COLUMN status INTEGER GENERATED ALWAYS AS (phase)",
        "ALTER TABLE steps ADD COLUMN rowid INTEGER DEFAULT 2",
        "UPDATE gen_metadata SET data = CAST(data AS TEXT)",
        "UPDATE steps SET metadata = x'0AFF'",
        "UPDATE gen_metadata SET data = x'12810002'",
        "UPDATE gen_metadata SET data = zeroblob(8388609)",
    ] {
        let (path, db) = conversation(home, "antigravity", SESSION);
        step(&db, 2, 3, 0);
        generation(&db, 9, &[2], "gemini-4-neon", [2, 11, 8]);
        db.execute_batch(sql).unwrap();
        drop(db);
        let events = scan_home(&storage, Some(home)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].total, 21);
        assert!(events[0].model.is_empty(), "{sql}");
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn ignores_oversized_sources_and_sensitive_model_fields_without_retaining_raw_values() {
    let temp = tempfile::tempdir().unwrap();
    let canonical = fs::canonicalize(temp.path()).unwrap();
    let home = canonical.as_path();
    let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
    write_transcript(home, "antigravity", SESSION, &line(7, 3, None));
    let (path, db) = conversation(home, "antigravity", SESSION);
    step(&db, 7, 3, 0);
    generation(&db, 1, &[7], "gemini-4-neon", [2, 11, 3]);
    drop(db);
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(256 * 1024 * 1024 + 1)
        .unwrap();
    assert!(scan_home(&storage, Some(home)).unwrap()[0].model.is_empty());
    fs::remove_file(path).unwrap();
    for model in [
        "gemini-4-neon/user-secret",
        "claude-opus-4-6:user-secret",
        "private-default",
        "model-placeholder-4",
        &"x".repeat(97),
    ] {
        let (path, db) = conversation(home, "antigravity", SESSION);
        step(&db, 7, 3, 0);
        generation(&db, 1, &[7], model, [2, 11, 3]);
        drop(db);
        let events = scan_home(&storage, Some(home)).unwrap();
        assert_eq!(events[0].total, 16);
        assert!(events[0].model.is_empty());
        fs::remove_file(path).unwrap();
    }
    let ledger = storage
        .load_usage_events::<serde_json::Value>(PROVIDER_ID, IDENTITY_KEY, LEDGER_SCHEMA)
        .unwrap();
    let stored = serde_json::to_string(&ledger).unwrap();
    for forbidden in [
        "ignored-prompt",
        "user-secret",
        "Not an authoritative",
        SESSION,
        "default",
        "placeholder",
    ] {
        assert!(!stored.contains(forbidden));
    }
}
