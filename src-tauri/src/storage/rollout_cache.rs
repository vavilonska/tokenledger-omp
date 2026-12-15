//! Rollout receipts live in log_file_cache; the evidence behind each receipt
//! is day-indexed so even a session spanning several months has a bounded replay.
use std::{collections::BTreeMap, path::Path};

use rusqlite::{params, Connection, OptionalExtension};

use super::{Storage, StorageError};

// A sealed week's final observation still depends on the closed post-guard.
const GUARD_MS: i64 = 600_000;

pub(super) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS codex_rollout_days (
           owner TEXT NOT NULL, path TEXT NOT NULL, day INTEGER NOT NULL,
           earliest_ms INTEGER NOT NULL, payload TEXT NOT NULL,
           PRIMARY KEY(owner, path, day)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS codex_rollout_recent ON codex_rollout_days(owner,day);
         CREATE TABLE IF NOT EXISTS codex_rollout_review (
           identity_key TEXT PRIMARY KEY, owner TEXT NOT NULL, verified_before_ms INTEGER NOT NULL
         ) WITHOUT ROWID;",
    )
}

impl Storage {
    /// Preserve the first disagreement across a rolling scan. Only a scan
    /// covering it can clear that disagreement; MAX means all facts matched.
    pub(crate) fn rollout_review(
        &self,
        identity: &str,
        owner: &str,
    ) -> Result<Option<i64>, StorageError> {
        Ok(self
            .connection()?
            .query_row(
                "SELECT verified_before_ms FROM codex_rollout_review WHERE identity_key=?1 AND owner=?2",
                params![identity, owner],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn set_rollout_review(
        &self,
        identity: &str,
        owner: &str,
        verified: Option<i64>,
    ) -> Result<(), StorageError> {
        let Some(verified) = verified else {
            self.connection()?.execute(
                "DELETE FROM codex_rollout_review WHERE identity_key=?1 AND owner=?2",
                params![identity, owner],
            )?;
            return Ok(());
        };
        self.connection()?.execute(
            "INSERT INTO codex_rollout_review VALUES(?1,?2,?3)
             ON CONFLICT(identity_key) DO UPDATE SET owner=excluded.owner,verified_before_ms=excluded.verified_before_ms",
            params![identity, owner, verified],
        )?;
        Ok(())
    }

    /// Replace exactly one file's evidence and its fingerprint atomically. An
    /// older day can change without any token delta (e.g. a quota-only row).
    /// Invalidate its cycle receipt in this same transaction, before a restart
    /// or an interrupted dual-source refresh can hide that change.
    pub(crate) fn publish_rollout(
        &self,
        scope: (&str, &str),
        path: &Path,
        fingerprint: Result<(u64, i64), &str>,
        receipt: &str,
        days: BTreeMap<i64, (i64, String)>,
        protected_changed: impl Fn(&str, &str, i64) -> Result<bool, serde_json::Error>,
    ) -> Result<(), StorageError> {
        let (identity, owner) = scope;
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let path = path.to_string_lossy();
        match fingerprint {
            Ok((size, modified)) => {
                tx.execute(
                    "INSERT INTO log_file_cache(provider_id,path,size,modified_nanos,events_json)
                     VALUES ('codex',?1,?2,?3,?4) ON CONFLICT(provider_id,path) DO UPDATE SET
                     size=excluded.size,modified_nanos=excluded.modified_nanos,events_json=excluded.events_json",
                    params![path, size as i64, modified, receipt],
                )?;
            }
            Err(old) => {
                if tx.execute(
                    "UPDATE log_file_cache SET events_json=?3 WHERE provider_id='codex' AND path=?1 AND events_json=?2",
                    params![path, old, receipt],
                )? == 0 {
                    return Err(StorageError::Database(rusqlite::Error::QueryReturnedNoRows));
                }
            }
        }
        let mut previous = tx
            .prepare("SELECT day,earliest_ms FROM codex_rollout_days WHERE owner=?1 AND path=?2")?
            .query_map(params![owner, path], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let protected = tx
            .query_row(
                "SELECT replay_ms FROM codex_archive WHERE identity_key=?1",
                [identity],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(|cut| cut.saturating_add(GUARD_MS));
        let mut reopen = false;
        {
            let mut prior = tx.prepare(
                "SELECT payload FROM codex_rollout_days WHERE owner=?1 AND path=?2 AND day=?3 AND payload<>?4",
            )?;
            let mut write = tx.prepare(
                "INSERT INTO codex_rollout_days VALUES(?1,?2,?3,?4,?5)
                 ON CONFLICT(owner,path,day) DO UPDATE SET earliest_ms=excluded.earliest_ms,payload=excluded.payload
                 WHERE payload<>excluded.payload OR earliest_ms<>excluded.earliest_ms",
            )?;
            for (day, (first, data)) in days {
                let old = previous.remove(&day).unwrap_or(i64::MAX);
                if let Some(through) =
                    protected.filter(|&through| !reopen && first.min(old) <= through)
                {
                    reopen = if old == i64::MAX {
                        true
                    } else if let Some(before) = prior
                        .query_row(params![owner, path, day, data], |row| {
                            row.get::<_, String>(0)
                        })
                        .optional()?
                    {
                        protected_changed(&before, &data, through)?
                    } else {
                        false
                    };
                }
                write.execute(params![owner, path, day, first, data])?;
            }
        }
        for (day, first) in previous {
            tx.execute(
                "DELETE FROM codex_rollout_days WHERE owner=?1 AND path=?2 AND day=?3",
                params![owner, path, day],
            )?;
            reopen |= protected.is_some_and(|through| first <= through);
        }
        if reopen {
            tx.execute(
                "DELETE FROM codex_archive WHERE identity_key=?1",
                [identity],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    /// A missing source no longer reports an in-flight call. Retain its
    /// completed evidence and invalidate the fingerprint for reappearance.
    pub(crate) fn detach_open_rollout(
        &self,
        scope: (&str, &str),
        path: &Path,
        original: &str,
        detached: &str,
        open_day: i64,
    ) -> Result<bool, StorageError> {
        let (identity, owner) = scope;
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let path = path.to_string_lossy();
        if tx.execute(
            "UPDATE log_file_cache SET events_json=?3 WHERE provider_id='codex' AND path=?1 AND events_json=?2",
            params![path, original, detached],
        )? == 0 {
            return Err(StorageError::Database(rusqlite::Error::QueryReturnedNoRows));
        }
        let first = tx.query_row(
            "DELETE FROM codex_rollout_days WHERE owner=?1 AND path=?2 AND day=?3 RETURNING earliest_ms",
            params![owner,path,open_day], |row| row.get::<_,i64>(0),
        ).optional()?;
        if let Some(start) = first {
            tx.execute(
                "DELETE FROM codex_archive WHERE identity_key=?1 AND replay_ms>=?2",
                params![identity, start.saturating_sub(GUARD_MS)],
            )?;
        }
        tx.commit()?;
        Ok(first.is_some())
    }

    pub(crate) fn read_rollout_days<T: serde::de::DeserializeOwned>(
        &self,
        owner: &str,
        first_day: i64,
        mut visit: impl FnMut(T),
    ) -> Result<(), StorageError> {
        let db = self.connection()?;
        let mut statement = db.prepare(
            "SELECT payload FROM codex_rollout_days INDEXED BY codex_rollout_recent WHERE owner=?1 AND day>=?2",
        )?;
        let mut rows = statement.query(params![owner, first_day])?;
        while let Some(row) = rows.next()? {
            let bytes = row
                .get_ref(0)?
                .as_bytes()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            visit(serde_json::from_slice(bytes)?);
        }
        Ok(())
    }
}
