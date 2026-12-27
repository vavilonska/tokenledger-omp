//! A rolling receipt for already priced, closed cycles preceding the
//! daily view and current attribution interval. Never cache a partial
//! replay as an independent ledger. Invalidations and fact writes are atomic.
use super::*;
use crate::pricing::ModelPricing;
use crate::providers::codex::observations::Point;
use sha2::{Digest, Sha256};

pub(crate) struct Replay<'a> {
    pub id: &'a str,
    pub pricing: &'a str,
    pub native: &'a [Point],
}

pub(crate) fn rate_key(pricing: &ModelPricing) -> String {
    // Hash the effective catalog, not its retrieval date. Regex order matters.
    let mut hash = Sha256::new();
    // Reproject sealed weeks once so corrected early resets also replace
    // cached boundaries and subtotals outside the normal replay suffix.
    hash.update(b"codex-archive:weekly-cache:4");
    hash.update(env!("CARGO_PKG_VERSION"));
    for catalog in [
        &pricing.primary.entries,
        &pricing.secondary.entries,
        &pricing.supplement.pricing,
    ] {
        let mut entries: Vec<_> = catalog.iter().collect();
        entries.sort_unstable_by_key(|(key, _)| *key);
        hash.update(format!("{entries:?}"));
    }
    let mut fast: Vec<_> = pricing.supplement.fast_multipliers.iter().collect();
    fast.sort_unstable_by_key(|(key, _)| *key);
    hash.update(format!("{fast:?}{:?}", pricing.supplement.alias_rules));
    crate::hashing::hex_digest(&hash.finalize())
}

pub(super) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS codex_archive (
        identity_key TEXT PRIMARY KEY, omp_owner TEXT NOT NULL, basis TEXT NOT NULL,
        replay_ms INTEGER NOT NULL, checked_ms INTEGER NOT NULL
    ) WITHOUT ROWID;
    CREATE TRIGGER IF NOT EXISTS archive_added AFTER INSERT ON local_usage_events
    WHEN NEW.provider_id IN ('codex','omp','pi') BEGIN
      DELETE FROM codex_archive WHERE
        (CASE NEW.provider_id WHEN 'omp' THEN omp_owner ELSE identity_key END)=NEW.identity_key
        AND (NEW.provider_id<>'pi' OR json_extract(NEW.event_json,'$.card_id')='codex')
        AND coalesce(json_extract(NEW.event_json,'$.started_ms'),unixepoch(json_extract(NEW.event_json,'$.timestamp'))*1000,0)<=replay_ms+600000;
    END;
    CREATE TRIGGER IF NOT EXISTS archive_changed AFTER UPDATE ON local_usage_events
    WHEN NEW.provider_id IN ('codex','omp','pi') OR OLD.provider_id IN ('codex','omp','pi') BEGIN
      DELETE FROM codex_archive WHERE
       ((CASE OLD.provider_id WHEN 'omp' THEN omp_owner ELSE identity_key END)=OLD.identity_key
        AND (OLD.provider_id<>'pi' OR json_extract(OLD.event_json,'$.card_id')='codex')
        AND coalesce(json_extract(OLD.event_json,'$.started_ms'),unixepoch(json_extract(OLD.event_json,'$.timestamp'))*1000,0)<=replay_ms+600000)
       OR ((CASE NEW.provider_id WHEN 'omp' THEN omp_owner ELSE identity_key END)=NEW.identity_key
        AND (NEW.provider_id<>'pi' OR json_extract(NEW.event_json,'$.card_id')='codex')
        AND coalesce(json_extract(NEW.event_json,'$.started_ms'),unixepoch(json_extract(NEW.event_json,'$.timestamp'))*1000,0)<=replay_ms+600000);
    END;
    CREATE TRIGGER IF NOT EXISTS archive_removed AFTER DELETE ON local_usage_events
    WHEN OLD.provider_id IN ('codex','omp','pi') BEGIN
      DELETE FROM codex_archive WHERE
        (CASE OLD.provider_id WHEN 'omp' THEN omp_owner ELSE identity_key END)=OLD.identity_key
        AND (OLD.provider_id<>'pi' OR json_extract(OLD.event_json,'$.card_id')='codex')
        AND coalesce(json_extract(OLD.event_json,'$.started_ms'),unixepoch(json_extract(OLD.event_json,'$.timestamp'))*1000,0)<=replay_ms+600000;
    END;
    CREATE TRIGGER IF NOT EXISTS archive_image_added AFTER INSERT ON omp_image_activity BEGIN
      DELETE FROM codex_archive WHERE omp_owner=NEW.owner AND NEW.started_ms<=replay_ms+600000;
    END;
    CREATE TRIGGER IF NOT EXISTS archive_image_changed AFTER UPDATE ON omp_image_activity BEGIN
      DELETE FROM codex_archive WHERE (omp_owner=OLD.owner AND OLD.started_ms<=replay_ms+600000)
                                  OR (omp_owner=NEW.owner AND NEW.started_ms<=replay_ms+600000);
    END;
    CREATE TRIGGER IF NOT EXISTS archive_image_removed AFTER DELETE ON omp_image_activity BEGIN
      DELETE FROM codex_archive WHERE omp_owner=OLD.owner AND OLD.started_ms<=replay_ms+600000;
    END;
    CREATE TRIGGER IF NOT EXISTS archive_cycle_added AFTER INSERT ON reset_cycle_usage
    WHEN NEW.provider_id='codex' BEGIN DELETE FROM codex_archive WHERE identity_key=NEW.identity_key; END;
    CREATE TRIGGER IF NOT EXISTS archive_cycle_removed AFTER DELETE ON reset_cycle_usage
    WHEN OLD.provider_id='codex' BEGIN DELETE FROM codex_archive WHERE identity_key=OLD.identity_key; END;
    CREATE TRIGGER IF NOT EXISTS archive_cycle_changed AFTER UPDATE ON reset_cycle_usage
    WHEN NEW.provider_id='codex' BEGIN DELETE FROM codex_archive WHERE identity_key=NEW.identity_key; END;")
}

impl Storage {
    pub(crate) fn archive_cutoff(
        &self,
        id: &str,
        rates: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>, StorageError> {
        Ok(self.connection()?.query_row("SELECT replay_ms FROM codex_archive WHERE identity_key=?1 AND basis=?2 AND checked_ms<=?3",
            params![id,rates,now.timestamp_millis()],|r|r.get::<_,i64>(0)).optional()?.and_then(DateTime::from_timestamp_millis))
    }

    pub(crate) fn archive_valid(
        &self,
        id: &str,
        from: DateTime<Utc>,
    ) -> Result<bool, StorageError> {
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM codex_archive WHERE identity_key=?1 AND replay_ms=?2)",
            params![id, from.timestamp_millis()],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn codex_replay<T: serde::de::DeserializeOwned>(
        &self,
        identity: &str,
        from: Option<DateTime<Utc>>,
    ) -> Result<(Vec<T>, Option<DateTime<Utc>>), StorageError> {
        if let Some(cut) = from {
            let db = self.connection()?;
            if db.query_row(
                "SELECT EXISTS(SELECT 1 FROM codex_archive WHERE identity_key=?1 AND replay_ms=?2)",
                params![identity, cut.timestamp_millis()],
                |r| r.get::<_, bool>(0),
            )? {
                let mut stmt=db.prepare("SELECT event_json FROM local_usage_events INDEXED BY codex_ledger_time WHERE provider_id='codex'
                    AND schema_version=1 AND identity_key=?1 AND unixepoch(json_extract(event_json,'$.timestamp'))>=?2 ORDER BY event_key")?;
                let rows = stmt.query_map(params![identity, cut.timestamp() - 600], |r| {
                    r.get::<_, String>(0)
                })?;
                let events = rows
                    .map(|r| Ok(serde_json::from_str(&r?)?))
                    .collect::<Result<_, StorageError>>()?;
                return Ok((events, from));
            }
        }
        Ok((self.load_usage_events("codex", identity, 1)?, None))
    }

    pub(crate) fn reopen_archive(&self, id: &str) -> Result<(), StorageError> {
        self.connection()?
            .execute("DELETE FROM codex_archive WHERE identity_key=?1", [id])?;
        Ok(())
    }

    pub(crate) fn omp_replay<T: serde::de::DeserializeOwned>(
        &self,
        owner: &str,
        now: DateTime<Utc>,
        request: Option<&Replay<'_>>,
        points: &[Point],
        conflicts: &[(i64, i64)],
    ) -> Result<(Vec<T>, Option<DateTime<Utc>>), StorageError> {
        let Some(replay) = request else {
            return Ok((self.load_usage_events("omp", owner, 1)?, None));
        };
        let db = self.connection()?;
        let from:Option<i64>=db.query_row("SELECT replay_ms FROM codex_archive WHERE identity_key=?1 AND omp_owner=?2 AND basis=?3 AND checked_ms<=?4",
            params![replay.id,owner,replay.pricing,now.timestamp_millis()],|r|r.get(0)).optional()?;
        if let Some(from) = from {
            let mut seen=db.prepare("SELECT EXISTS(SELECT 1 FROM quota_observations WHERE identity_key=?1 AND reset_ms=?2 AND source=?3 AND event_ms=?4 AND used_percent=?5)")?;
            let mut stable = true;
            for (source, observations) in [("omp_history", points), ("codex_jsonl", replay.native)]
            {
                for p in observations
                    .iter()
                    .filter(|p| p.reset_ms.saturating_sub(604_800_000) < from)
                {
                    if !seen.query_row(
                        params![replay.id, p.reset_ms, source, p.at_ms, p.percent],
                        |r| r.get::<_, bool>(0),
                    )? {
                        stable = false;
                        break;
                    }
                }
            }
            // A damaged OMP receipt may have neither metered rows nor open
            // turns to invalidate the archive. Let the normal journal commit
            // the veto and the recomputed weeks together, once per new span.
            if stable && !conflicts.is_empty() {
                let mut known = db.prepare(
                    "SELECT 1 FROM quota_vetoes WHERE identity_key=?1 AND source='omp_history'
                     AND first_ms=?2 AND last_ms=?3",
                )?;
                for &(start, end) in conflicts {
                    if start <= from + 600_000 && !known.exists(params![replay.id, start, end])? {
                        stable = false;
                        break;
                    }
                }
            }
            if stable {
                // Include the second straddling the cut (the cycle comparison
                // below uses the original sub-second event timestamp).
                let mut stmt = db.prepare(
                    "SELECT event_json FROM local_usage_events INDEXED BY omp_ledger_time
                    WHERE provider_id='omp' AND schema_version=1 AND identity_key=?1
                    AND unixepoch(json_extract(event_json,'$.timestamp'))>=?2
                    ORDER BY unixepoch(json_extract(event_json,'$.timestamp')),event_key",
                )?;
                let mut rows = stmt.query(params![owner, from.div_euclid(1000) - 600])?;
                let mut events = Vec::new();
                while let Some(row) = rows.next()? {
                    events.push(serde_json::from_slice(
                        row.get_ref(0)?
                            .as_bytes()
                            .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    )?);
                }
                return Ok((events, DateTime::from_timestamp_millis(from)));
            }
        }
        drop(db);
        Ok((self.load_usage_events("omp", owner, 1)?, None))
    }
}

pub(crate) fn checkpoint(
    db: &Connection,
    replay: &Replay<'_>,
    owner: Option<&str>,
    now: DateTime<Utc>,
    weeks: &[ResetCycleUsage],
) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM codex_archive WHERE identity_key=?1",
        [replay.id],
    )?;
    if replay.id.is_empty() {
        return Ok(());
    }
    // The native ledger has its own proven identity. A missing OMP binding
    // blocks inference, not native replay. The empty key can never match a
    // verified OMP hash, so the first verified scan rebuilds that prefix.
    let owner = owner.unwrap_or_default();
    let bound = (now - chrono::Duration::days(32)).timestamp_millis();
    let Some(cut) = weeks
        .iter()
        .filter_map(|c| c.ended_at)
        .map(|t| t.timestamp_millis())
        .filter(|&t| t <= bound)
        .max()
    else {
        return Ok(());
    };
    if weeks.iter().any(|c| {
        c.started_at.timestamp_millis() < cut
            && c.ended_at.is_none_or(|end| end.timestamp_millis() > cut)
    }) {
        return Ok(());
    }
    db.execute_batch("CREATE INDEX IF NOT EXISTS omp_ledger_time ON local_usage_events(identity_key,unixepoch(json_extract(event_json,'$.timestamp'))) WHERE provider_id='omp' AND schema_version=1")?;
    db.execute_batch("CREATE INDEX IF NOT EXISTS codex_ledger_time ON local_usage_events(identity_key,unixepoch(json_extract(event_json,'$.timestamp'))) WHERE provider_id='codex' AND schema_version=1")?;
    db.execute(
        "INSERT INTO codex_archive VALUES(?1,?2,?3,?4,?5)",
        params![
            replay.id,
            owner,
            replay.pricing,
            cut,
            now.timestamp_millis()
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn archived_cycles_reopen_for_late_facts_older_samples_or_a_changed_rate_card() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let end = now - chrono::Duration::days(35);
        let request = Replay {
            id: "a",
            pricing: "rates",
            native: &[],
        };
        let cycle: ResetCycleUsage = serde_json::from_value(json!({
            "startedAt":end-chrono::Duration::weeks(1),"endedAt":end,"scheduledResetAt":end,
            "usage":{"tokens":1,"estimatedCostUsd":3.0,"estimateComplete":true}
        }))
        .unwrap();
        let store = Storage::open(&path).unwrap();
        let record = |db: &Storage, key: &str, t: DateTime<Utc>| {
            db.record_usage_events("omp", "a", 1, &[json!({"timestamp":t,"label":key})], |_| {
                Ok(key.to_owned())
            })
            .unwrap();
        };
        record(&store, "archive", end - chrono::Duration::days(1));
        store
            .codex_refresh(|db| Ok(checkpoint(db, &request, Some("a"), now, &[cycle])?))
            .unwrap();
        drop(store);
        let store = Storage::open(&path).unwrap();
        record(&store, "open", now);
        let load = |req: &Replay<'_>, points: &[Point]| {
            store
                .omp_replay::<Value>("a", now, Some(req), points, &[])
                .unwrap()
        };
        let (open, cut) = load(&request, &[]);
        assert_eq!(cut, Some(end));
        assert_eq!(open, vec![json!({"timestamp":now,"label":"open"})]);
        assert_eq!(
            load(
                &Replay {
                    pricing: "changed",
                    ..request
                },
                &[]
            )
            .0
            .len(),
            2
        );
        let point = Point {
            at_ms: end.timestamp_millis() - 1,
            reset_ms: end.timestamp_millis(),
            percent: 100.,
        };
        assert_eq!(load(&request, &[point]).0.len(), 2);
        record(&store, "late", end - chrono::Duration::minutes(1));
        let (facts, cut) = load(&request, &[]);
        assert!(cut.is_none());
        assert_eq!(facts.len(), 3);
    }

    #[test]
    fn new_ledger_rolls_past_first_wham_and_reopens_on_a_native_correction() {
        let dir = tempfile::tempdir().unwrap();
        let store = Storage::open(&dir.path().join("usage.db")).unwrap();
        let first = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let request = Replay {
            id: "a",
            pricing: "rates",
            native: &[],
        };
        let record = |key: &str, day: i64| {
            store
                .record_usage_events(
                    "codex",
                    "a",
                    1,
                    &[json!({"timestamp":first+chrono::Duration::days(day)})],
                    |_| Ok(key.into()),
                )
                .unwrap()
        };
        record("first", 0);
        record("second", 8);
        record("recent", 40);
        store
            .codex_refresh(|db| {
                db.execute(
                    "INSERT INTO quota_windows VALUES('a',?1,'wham',?2,?2,0,0,NULL)",
                    params![
                        first.timestamp_millis() + 604800000,
                        first.timestamp_millis()
                    ],
                )?;
                checkpoint(db, &request, Some("a"), first, &[])?;
                Ok(())
            })
            .unwrap();
        assert_eq!(store.archive_cutoff("a", "rates", first).unwrap(), None);
        for (week, expected) in [(1, 2), (2, 1)] {
            let end = first + chrono::Duration::weeks(week);
            let now = end + chrono::Duration::days(33);
            let cycle:ResetCycleUsage=serde_json::from_value(json!({"startedAt":end-chrono::Duration::weeks(1),"endedAt":end,"scheduledResetAt":end,
                "usage":{"tokens":1,"estimatedCostUsd":3.0,"estimateComplete":true}})).unwrap();
            store
                .codex_refresh(|db| Ok(checkpoint(db, &request, Some("a"), now, &[cycle])?))
                .unwrap();
            let cut = store.archive_cutoff("a", "rates", now).unwrap();
            assert_eq!(cut, Some(end));
            assert_eq!(
                store.codex_replay::<Value>("a", cut).unwrap().0.len(),
                expected
            );
        }
        record("late", 1);
        let (rows, cut) = store
            .codex_replay::<Value>("a", Some(first + chrono::Duration::weeks(2)))
            .unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(cut, None);
    }

    #[test]
    fn unmatched_omp_preserves_native_replay_but_cannot_certify_a_bound_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        let end = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let now = end + chrono::Duration::days(45);
        let replay = Replay {
            id: "native",
            pricing: "rates",
            native: &[],
        };
        let cycle: ResetCycleUsage = serde_json::from_value(
            json!({"startedAt":end-chrono::Duration::weeks(1),"endedAt":end,"scheduledResetAt":end,
            "usage":{"tokens":1,"estimatedCostUsd":3.0,"estimateComplete":true}}),
        )
        .unwrap();
        let store = Storage::open(&path).unwrap();
        for (source, owner) in [("codex", "native"), ("omp", "bound")] {
            for (key, at) in [("old", end - chrono::Duration::days(2)), ("active", now)] {
                store
                    .record_usage_events(source, owner, 1, &[json!({"timestamp":at})], |_| {
                        Ok(key.into())
                    })
                    .unwrap();
            }
        }
        drop(store);
        for _ in 0..2 {
            let store = Storage::open(&path).unwrap();
            store
                .codex_refresh(|db| {
                    Ok(checkpoint(
                        db,
                        &replay,
                        None,
                        now,
                        std::slice::from_ref(&cycle),
                    )?)
                })
                .unwrap();
            let cut = store.archive_cutoff("native", "rates", now).unwrap();
            assert_eq!(
                store.codex_replay::<Value>("native", cut).unwrap(),
                (vec![json!({"timestamp":now})], Some(end))
            );
            let (events, from) = store
                .omp_replay::<Value>("bound", now, Some(&replay), &[], &[])
                .unwrap();
            assert_eq!(from, None);
            assert!(events.contains(&json!({"timestamp":end-chrono::Duration::days(2)})));
        }
    }

    #[test]
    fn vetoes_reopen_their_own_guard_including_requests_finishing_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        let cut = 1_800_000_000_000;
        let edge = cut + 600000;
        let at = DateTime::from_timestamp_millis(cut).unwrap();
        let store = Storage::open(&path).unwrap();
        let checkpoint = || {
            store.codex_refresh(|db|{
            db.execute("INSERT OR REPLACE INTO codex_archive VALUES ('native','bound','rates',?1,?1),('unrelated','other','rates',?1,?1)",[cut])?;
            Ok(())
        }).unwrap()
        };
        checkpoint();
        let record = |key: &str, start: i64| {
            store.record_usage_events("pi","native",1,
            &[json!({"timestamp":at+chrono::Duration::days(1),"started_ms":start,"card_id":"codex"})],|_|Ok(key.into())).unwrap()
        };
        record("outside", edge + 1);
        store
            .record_omp_images("bound", &[("after".into(), edge + 1, edge + 1)])
            .unwrap();
        assert!(store.archive_valid("native", at).unwrap());
        record("overlap", edge);
        assert!(!store.archive_valid("native", at).unwrap());
        assert!(store.archive_valid("unrelated", at).unwrap());
        checkpoint();
        store
            .record_omp_images("bound", &[("after".into(), edge, edge + 1)])
            .unwrap();
        drop(store);
        let store = Storage::open(&path).unwrap();
        assert!(!store.archive_valid("native", at).unwrap());
        assert!(store.archive_valid("unrelated", at).unwrap());
    }
}
