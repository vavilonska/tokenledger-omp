use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};

use super::{Storage, StorageError};

pub(super) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS pi_codex_receipts (
           path TEXT NOT NULL, owner TEXT NOT NULL, parser INTEGER NOT NULL,
           fingerprint BLOB, shared INTEGER NOT NULL,
           PRIMARY KEY(path,owner)
         ) WITHOUT ROWID;
         CREATE TRIGGER IF NOT EXISTS pi_cache_insert AFTER INSERT ON log_file_cache
         WHEN NEW.provider_id='pi' BEGIN
           DELETE FROM pi_codex_receipts WHERE path=NEW.path;
         END;
         CREATE TRIGGER IF NOT EXISTS pi_cache_update AFTER UPDATE ON log_file_cache
         WHEN OLD.provider_id='pi' OR NEW.provider_id='pi' BEGIN
           DELETE FROM pi_codex_receipts WHERE path IN (OLD.path,NEW.path);
         END;
         CREATE TRIGGER IF NOT EXISTS pi_cache_delete AFTER DELETE ON log_file_cache
         WHEN OLD.provider_id='pi' BEGIN
           DELETE FROM pi_codex_receipts WHERE path=OLD.path;
         END;
         CREATE TRIGGER IF NOT EXISTS pi_ledger_delete AFTER DELETE ON local_usage_events
         WHEN OLD.provider_id='pi' BEGIN DELETE FROM pi_codex_receipts; END;
         CREATE TRIGGER IF NOT EXISTS pi_ledger_rekey AFTER UPDATE ON local_usage_events
         WHEN OLD.provider_id='pi' AND (NEW.provider_id!=OLD.provider_id
             OR NEW.event_key!=OLD.event_key OR NEW.identity_key!=OLD.identity_key
             OR NEW.schema_version!=OLD.schema_version) BEGIN
           DELETE FROM pi_codex_receipts;
         END;
         CREATE INDEX IF NOT EXISTS pi_ledger_time ON local_usage_events(
           identity_key, coalesce(CASE WHEN json_valid(event_json)
             THEN unixepoch(json_extract(event_json,'$.timestamp')) END,9223372036854775807)
         ) WHERE provider_id='pi' AND schema_version=1;
         CREATE TABLE IF NOT EXISTS pi_codex_open (
           identity_key TEXT PRIMARY KEY, started_ms INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TRIGGER IF NOT EXISTS pi_open_added AFTER INSERT ON pi_codex_open BEGIN
           DELETE FROM codex_archive WHERE identity_key=NEW.identity_key
             AND NEW.started_ms<=replay_ms+600000;
         END;
         CREATE TRIGGER IF NOT EXISTS pi_open_changed AFTER UPDATE ON pi_codex_open BEGIN
           DELETE FROM codex_archive WHERE identity_key=NEW.identity_key
             AND min(OLD.started_ms,NEW.started_ms)<=replay_ms+600000;
         END;
         CREATE TRIGGER IF NOT EXISTS pi_open_removed AFTER DELETE ON pi_codex_open BEGIN
           DELETE FROM codex_archive WHERE identity_key=OLD.identity_key
             AND OLD.started_ms<=replay_ms+600000;
         END;",
    )
}

impl Storage {
    pub(crate) fn pi_receipt_matches(
        &self,
        path: &Path,
        owner: &str,
        parser: u8,
        fingerprint: &[u8],
    ) -> Result<bool, StorageError> {
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM pi_codex_receipts
             WHERE path=?1 AND owner=?2 AND parser=?3 AND fingerprint=?4)",
            params![path.to_string_lossy(), owner, parser, fingerprint],
            |r| r.get(0),
        )?)
    }

    // Publish only after the account's journal transaction has committed. The
    // shared parser envelope still carries every card, never the account key.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_pi_log(
        &self,
        path: &Path,
        owner: &str,
        parser: u8,
        metadata: (u64, i64),
        fingerprint: &[u8],
        json: &str,
        shared: bool,
    ) -> Result<(), StorageError> {
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        let path = path.to_string_lossy();
        tx.execute(
            "INSERT INTO log_file_cache(provider_id,path,size,modified_nanos,events_json)
             VALUES('pi',?1,?2,?3,?4) ON CONFLICT(provider_id,path) DO UPDATE SET
               size=excluded.size,modified_nanos=excluded.modified_nanos,events_json=excluded.events_json
             WHERE size!=excluded.size OR modified_nanos!=excluded.modified_nanos OR events_json!=excluded.events_json",
            params![path, metadata.0 as i64, metadata.1, json],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO pi_codex_receipts VALUES(?1,?2,?3,?4,?5)",
            params![path, owner, parser, fingerprint, shared],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Enumerate only the covering path index and compact retention receipts.
    /// A missing file with mixed cards must keep its envelope for other owners.
    pub(crate) fn unlisted_pi_logs(
        &self,
        identity: &str,
        parser: u8,
        current: &[PathBuf],
    ) -> Result<Vec<(PathBuf, bool)>, StorageError> {
        let db = self.connection()?;
        if !Self::log_cache_matches_identity(&db, identity, "codex")? {
            return Ok(Vec::new());
        }
        let mut stmt = db.prepare(
            "SELECT c.path,r.path IS NOT NULL FROM log_file_cache c
             LEFT JOIN pi_codex_receipts r ON r.path=c.path AND r.owner=?1 AND r.parser=?2
             WHERE c.provider_id='pi' AND r.shared IS NOT 1 ORDER BY c.path",
        )?;
        let mut rows = stmt.query(params![identity, parser])?;
        let mut unlisted = Vec::new();
        while let Some(row) = rows.next()? {
            let path = Path::new(row.get_ref(0)?.as_str().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?);
            if current.binary_search_by(|p| p.as_path().cmp(path)).is_err() {
                unlisted.push((path.to_path_buf(), row.get(1)?));
            }
        }
        Ok(unlisted)
    }

    pub(crate) fn prune_committed_pi_log(
        &self,
        path: &Path,
        owner: &str,
        parser: u8,
    ) -> Result<(), StorageError> {
        self.connection()?.execute(
            "DELETE FROM log_file_cache WHERE provider_id='pi' AND path=?1 AND EXISTS(
               SELECT 1 FROM pi_codex_receipts WHERE path=?1 AND owner=?2 AND parser=?3 AND shared=0)",
            params![path.to_string_lossy(), owner, parser],
        )?;
        Ok(())
    }

    // A NULL stamp can retire an exact missing mixed envelope, but cannot
    // serve as a hit if a file subsequently reappears at that path.
    pub(crate) fn mark_pi_recovered(
        &self,
        path: &Path,
        owner: &str,
        parser: u8,
        json: &str,
    ) -> Result<(), StorageError> {
        self.connection()?.execute(
            "INSERT OR REPLACE INTO pi_codex_receipts
             SELECT path,?2,?3,NULL,1 FROM log_file_cache
             WHERE provider_id='pi' AND path=?1 AND events_json=?4",
            params![path.to_string_lossy(), owner, parser, json],
        )?;
        Ok(())
    }

    /// The union of open-ended intervals starts at their minimum. Remember
    /// only that boundary for invalidation; each scan still supplies all
    /// individual turns to coverage, never a fabricated closed usage event.
    pub(crate) fn sync_pi_open(
        &self,
        identity: &str,
        earliest: Option<i64>,
    ) -> Result<(), StorageError> {
        let db = self.connection()?;
        if let Some(start) = earliest {
            db.execute(
                "INSERT INTO pi_codex_open VALUES(?1,?2) ON CONFLICT(identity_key)
                 DO UPDATE SET started_ms=excluded.started_ms WHERE started_ms!=excluded.started_ms",
                params![identity, start],
            )?;
        } else {
            db.execute(
                "DELETE FROM pi_codex_open WHERE identity_key=?1",
                [identity],
            )?;
        }
        Ok(())
    }

    /// Index the end, not the start: a long request may begin well before
    /// the replay guard and finish inside it. Undatable rows must not be
    /// silently discarded by a SQL NULL comparison.
    pub(crate) fn pi_replay<T: serde::de::DeserializeOwned>(
        &self,
        identity: &str,
        since_ms: i64,
    ) -> Result<Vec<T>, StorageError> {
        let db = self.connection()?;
        let mut stmt = db.prepare(
            "SELECT event_json FROM local_usage_events INDEXED BY pi_ledger_time
             WHERE provider_id='pi' AND schema_version=1 AND identity_key=?1
               AND coalesce(CASE WHEN json_valid(event_json)
                 THEN unixepoch(json_extract(event_json,'$.timestamp')) END,9223372036854775807)>=?2
             ORDER BY event_key",
        )?;
        let mut rows = stmt.query(params![identity, since_ms.div_euclid(1000)])?;
        let mut events = Vec::new();
        while let Some(row) = rows.next()? {
            let bytes = row
                .get_ref(0)?
                .as_bytes()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            events.push(serde_json::from_slice(bytes)?);
        }
        Ok(events)
    }
}
