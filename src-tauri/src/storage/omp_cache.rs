use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use rusqlite::{params, Connection, OptionalExtension};

use super::{Storage, StorageError};

fn text<'a>(row: &'a rusqlite::Row<'_>) -> rusqlite::Result<&'a str> {
    row.get_ref(0)?.as_str().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

/// A receipt is published only after the usage transaction commits. Cache
/// replacements (including writes by an older binary) cannot inherit one.
/// A destructive journal change also invalidates any prior proof of retention.
pub(super) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS omp_log_receipts (
           serial INTEGER PRIMARY KEY AUTOINCREMENT,
           path TEXT NOT NULL UNIQUE,
           owner TEXT NOT NULL,
           parser INTEGER NOT NULL,
           fingerprint BLOB NOT NULL
         );
         CREATE TABLE IF NOT EXISTS omp_image_activity (
           event_key TEXT PRIMARY KEY,
           owner TEXT NOT NULL,
           started_ms INTEGER NOT NULL,
           ended_ms INTEGER NOT NULL
         ) WITHOUT ROWID;
         DROP INDEX IF EXISTS omp_image_owner;
         CREATE INDEX IF NOT EXISTS omp_image_owner_end
           ON omp_image_activity(owner,ended_ms,started_ms);
         CREATE TRIGGER IF NOT EXISTS omp_image_removed AFTER DELETE ON omp_image_activity BEGIN
           DELETE FROM omp_log_receipts;
         END;
         CREATE TABLE IF NOT EXISTS omp_open_activity (
           owner TEXT PRIMARY KEY, started_ms INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TRIGGER IF NOT EXISTS omp_open_added AFTER INSERT ON omp_open_activity BEGIN
           DELETE FROM codex_archive WHERE omp_owner=NEW.owner AND NEW.started_ms<=replay_ms+600000;
         END;
         CREATE TRIGGER IF NOT EXISTS omp_open_changed AFTER UPDATE ON omp_open_activity BEGIN
           DELETE FROM codex_archive WHERE omp_owner=NEW.owner
             AND min(OLD.started_ms,NEW.started_ms)<=replay_ms+600000;
         END;
         CREATE TRIGGER IF NOT EXISTS omp_open_removed AFTER DELETE ON omp_open_activity BEGIN
           DELETE FROM codex_archive WHERE omp_owner=OLD.owner AND OLD.started_ms<=replay_ms+600000;
         END;
         CREATE TRIGGER IF NOT EXISTS omp_cache_insert AFTER INSERT ON log_file_cache
         WHEN NEW.provider_id = 'omp' BEGIN
           DELETE FROM omp_log_receipts WHERE path = NEW.path;
         END;
         CREATE TRIGGER IF NOT EXISTS omp_cache_update AFTER UPDATE ON log_file_cache
         WHEN OLD.provider_id = 'omp' BEGIN
           DELETE FROM omp_log_receipts WHERE path = OLD.path;
         END;
         CREATE TRIGGER IF NOT EXISTS omp_cache_delete AFTER DELETE ON log_file_cache
         WHEN OLD.provider_id = 'omp' BEGIN
           DELETE FROM omp_log_receipts WHERE path = OLD.path;
         END;
         CREATE TRIGGER IF NOT EXISTS omp_ledger_delete AFTER DELETE ON local_usage_events
         WHEN OLD.provider_id = 'omp' BEGIN
           DELETE FROM omp_log_receipts;
         END;
         CREATE TRIGGER IF NOT EXISTS omp_ledger_rekey AFTER UPDATE ON local_usage_events
         WHEN OLD.provider_id = 'omp' AND (NEW.provider_id != OLD.provider_id
              OR NEW.event_key != OLD.event_key OR NEW.identity_key != OLD.identity_key
              OR NEW.schema_version != OLD.schema_version) BEGIN
           DELETE FROM omp_log_receipts;
         END;",
    )?;
    // A pre-summary receipt still proves retention for a deleted file, but
    // cannot answer a live activity query. Upgrade it on the next stable read.
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('omp_log_receipts') WHERE name='activity_json')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        db.execute_batch("ALTER TABLE omp_log_receipts ADD COLUMN activity_json TEXT")?;
    }
    Ok(())
}

type UnlistedLogs = Vec<(PathBuf, Option<i64>)>;

impl Storage {
    pub(crate) fn sync_omp_open(
        &self,
        owner: &str,
        earliest: Option<i64>,
    ) -> Result<(), StorageError> {
        let db = self.connection()?;
        if let Some(start) = earliest {
            db.execute(
                "INSERT INTO omp_open_activity VALUES(?1,?2) ON CONFLICT(owner)
                 DO UPDATE SET started_ms=excluded.started_ms WHERE started_ms!=excluded.started_ms",
                params![owner,start],
            )?;
        } else {
            db.execute("DELETE FROM omp_open_activity WHERE owner=?1", [owner])?;
        }
        Ok(())
    }

    /// Image generation can veto a silent interval, but cannot add a request,
    /// tokens or money to the text ledger. Preserve only a digest and times.
    pub(crate) fn record_omp_images(
        &self,
        owner: &str,
        spans: &[(String, i64, i64)],
    ) -> Result<(), StorageError> {
        if spans.is_empty() {
            return Ok(());
        }
        let mut db = self.connection()?;
        let tx = db.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO omp_image_activity(event_key,owner,started_ms,ended_ms)
                 SELECT ?1,?2,?3,?4 WHERE NOT EXISTS (
                    SELECT 1 FROM local_usage_events
                    WHERE provider_id='omp' AND event_key=?1 AND identity_key<>?2
                 ) ON CONFLICT(event_key) DO UPDATE SET
                    started_ms=min(started_ms,excluded.started_ms),
                    ended_ms=max(ended_ms,excluded.ended_ms)
                 WHERE owner=excluded.owner AND
                   (started_ms>excluded.started_ms OR ended_ms<excluded.ended_ms)",
            )?;
            for (key, start, end) in spans {
                insert.execute(params![key, owner, start, end])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn has_omp_images(&self, owner: &str) -> Result<bool, StorageError> {
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM omp_image_activity WHERE owner=?1)",
            [owner],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn load_omp_images(
        &self,
        owner: &str,
        replay_from: Option<chrono::DateTime<chrono::Utc>>,
        activity: &mut Vec<(i64, i64)>,
    ) -> Result<(), StorageError> {
        let db = self.connection()?;
        let mut select = db.prepare(
            "SELECT DISTINCT started_ms,ended_ms FROM omp_image_activity
             INDEXED BY omp_image_owner_end WHERE owner=?1 AND ended_ms>=?2",
        )?;
        // Closed intervals that start earlier can still overlap the guard.
        let from_ms =
            replay_from.map_or(i64::MIN, |t| t.timestamp_millis().saturating_sub(600_000));
        let mut rows = select.query(params![owner, from_ms])?;
        while let Some(row) = rows.next()? {
            activity.push((row.get(0)?, row.get(1)?));
        }
        Ok(())
    }

    /// Enumerate the covering path index, not events_json. The serial pins a
    /// particular receipt so a simultaneous refresh cannot lose its cache.
    pub(crate) fn unlisted_guarded_logs(
        &self,
        provider: &str,
        identity: &str,
        identity_provider: &str,
        owner: &str,
        current: &HashSet<&Path>,
    ) -> Result<(bool, UnlistedLogs), StorageError> {
        let db = self.connection()?;
        let legacy = Self::log_cache_matches_identity(&db, identity, identity_provider)?;
        let mut statement = db.prepare(
            "SELECT c.path, r.serial FROM log_file_cache c
             LEFT JOIN omp_log_receipts r ON c.provider_id = 'omp' AND r.path = c.path
             WHERE c.provider_id = ?1 AND (r.serial IS NULL OR r.owner = ?2)
             ORDER BY c.path",
        )?;
        let mut rows = statement.query(params![provider, owner])?;
        let mut unlisted = Vec::new();
        while let Some(row) = rows.next()? {
            let path = Path::new(text(row)?);
            if !current.contains(path) {
                unlisted.push((path.to_path_buf(), row.get(1)?));
            }
        }
        Ok((legacy, unlisted))
    }

    /// Old caches have no receipt. Inspect provenance without deserializing
    /// their event vectors or copying an unrelated payload out of SQLite.
    pub(crate) fn guarded_log_payload(
        &self,
        provider: &str,
        path: &Path,
        fingerprint: Option<(u64, i64)>,
        mut accept: impl FnMut(&str) -> bool,
    ) -> Result<Option<String>, StorageError> {
        let db = self.connection()?;
        let mut statement = db.prepare(
            "SELECT rowid FROM log_file_cache WHERE provider_id=?1 AND path=?2
             AND (?3 IS NULL OR (size=?3 AND modified_nanos=?4))",
        )?;
        let mut rows = statement.query(params![
            provider,
            path.to_string_lossy(),
            fingerprint.map(|f| f.0 as i64),
            fingerprint.map(|f| f.1)
        ])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let rowid: i64 = row.get(0)?;
        // The canonical serializer puts the schema and owner before the
        // events array. A rejected owner then costs one bounded prefix read,
        // even if the old array occupies hundreds of megabytes. Keep `rows`
        // active to pin the same SQLite read snapshot through the payload read.
        let blob = db.blob_open(
            rusqlite::MAIN_DB,
            c"log_file_cache",
            c"events_json",
            rowid,
            true,
        )?;
        let mut prefix = [0_u8; 160];
        let mut screened = false;
        if blob.len() > prefix.len() {
            blob.read_at_exact(&mut prefix, 0)?;
            let marker = b",\"events\":[";
            if let Some(end) = prefix.strip_prefix(b"{\"schema_version\":").and_then(|_| {
                prefix
                    .windows(marker.len())
                    .position(|bytes| bytes == marker)
            }) {
                prefix[end] = b'}';
                if let Ok(header) = std::str::from_utf8(&prefix[..=end]) {
                    if !accept(header) {
                        return Ok(None);
                    }
                    screened = true;
                }
            }
        }
        let mut body = db.prepare("SELECT events_json FROM log_file_cache WHERE rowid=?1")?;
        let mut payload = body.query([rowid])?;
        let Some(row) = payload.next()? else {
            return Ok(None);
        };
        let json = text(row)?;
        Ok((screened || accept(json)).then(|| json.to_owned()))
    }

    /// No row permits legacy recovery. A row without matching evidence
    /// requires a fresh parse, even if size and mtime happen to agree.
    pub(crate) fn omp_receipt(
        &self,
        path: &Path,
        owner: &str,
        parser: u8,
        fingerprint: &[u8],
    ) -> Result<Option<Option<String>>, StorageError> {
        let db = self.connection()?;
        let mut statement = db.prepare(
            "SELECT CASE WHEN owner=?2 AND parser=?3 AND fingerprint=?4 THEN activity_json END
             FROM omp_log_receipts WHERE path=?1",
        )?;
        Ok(statement
            .query_row(
                params![path.to_string_lossy(), owner, parser, fingerprint],
                |r| r.get(0),
            )
            .optional()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_omp_log(
        &self,
        path: &Path,
        owner: &str,
        parser: u8,
        metadata: (u64, i64),
        fingerprint: &[u8],
        json: &str,
        activity: &str,
    ) -> Result<(), StorageError> {
        let mut db = self.connection()?;
        let transaction = db.transaction()?;
        let path = path.to_string_lossy();
        transaction.execute(
            "INSERT OR REPLACE INTO log_file_cache(provider_id,path,size,modified_nanos,events_json)
             VALUES ('omp',?1,?2,?3,?4)",
            params![path, metadata.0 as i64, metadata.1, json],
        )?;
        transaction.execute(
            "INSERT INTO omp_log_receipts(path,owner,parser,fingerprint,activity_json)
             VALUES (?1,?2,?3,?4,?5)",
            params![path, owner, parser, fingerprint, activity],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub(crate) fn prune_omp_receipts(&self, serials: &[i64]) -> Result<(), StorageError> {
        if serials.is_empty() {
            return Ok(());
        }
        let mut db = self.connection()?;
        let transaction = db.transaction()?;
        {
            let mut statement = transaction.prepare(
                "DELETE FROM log_file_cache WHERE provider_id='omp' AND path=(
                    SELECT path FROM omp_log_receipts WHERE serial=?1)",
            )?;
            for serial in serials {
                statement.execute([serial])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }
}
