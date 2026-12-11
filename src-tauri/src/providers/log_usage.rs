use std::{
    collections::HashSet,
    fs::{self, File, Metadata},
    io::{self, Read},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::{
    models::UsageHistory,
    storage::{Storage, StorageError},
};

/// Cross-platform metadata key for one local log file. Nanosecond precision avoids stale cache hits
/// when sync tools or fast writers replace a same-sized file more than once inside one millisecond.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogFileFingerprint {
    pub size: u64,
    pub modified_nanos: i64,
}

impl LogFileFingerprint {
    pub fn from_metadata(metadata: &Metadata) -> Option<Self> {
        Some(Self {
            size: metadata.len(),
            modified_nanos: system_time_nanos(metadata.modified().ok()?),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LogCacheError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("parsed local log events could not be cached")]
    Encode(#[from] serde_json::Error),
}

#[derive(Deserialize)]
struct CachedLogEvents<T> {
    schema_version: u8,
    identity_hash: Option<String>,
    events: Vec<T>,
}

#[derive(Serialize)]
struct CachedLogEventsRef<'a, T> {
    schema_version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    identity_hash: Option<&'a str>,
    events: &'a [T],
}

/// Loads one parsed log file from the persistent cache or refreshes it from disk. An unreadable file
/// is deliberately not an error for the whole provider and never becomes a cached empty result; its
/// stale cache row is removed so a later refresh retries the source file.
pub fn load_or_parse_log<T>(
    storage: &Storage,
    provider_id: &str,
    path: &Path,
    schema_version: u8,
    parse: impl FnOnce(&str) -> Vec<T>,
) -> Result<Option<Vec<T>>, LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            if error.kind() == std::io::ErrorKind::NotFound {
                crate::logging::local_usage_file_recovered(provider_id, path);
            } else {
                crate::logging::local_usage_file_failed(provider_id, path);
            }
            storage.remove_log_events(provider_id, path)?;
            return Ok(None);
        }
    };
    let Some(fingerprint) = LogFileFingerprint::from_metadata(&metadata) else {
        crate::logging::local_usage_file_failed(provider_id, path);
        storage.remove_log_events(provider_id, path)?;
        return Ok(None);
    };
    if let Some(events) = storage
        .load_log_events(
            provider_id,
            path,
            fingerprint.size,
            fingerprint.modified_nanos,
        )?
        .as_deref()
        .and_then(|json| serde_json::from_str::<CachedLogEvents<T>>(json).ok())
        .filter(|cached| cached.schema_version == schema_version)
        .map(|cached| cached.events)
    {
        crate::logging::local_usage_file_recovered(provider_id, path);
        crate::app_debug!("cache", "local usage cache hit for {provider_id}");
        return Ok(Some(events));
    }

    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(_) => {
            crate::logging::local_usage_file_failed(provider_id, path);
            storage.remove_log_events(provider_id, path)?;
            return Ok(None);
        }
    };
    crate::logging::local_usage_file_recovered(provider_id, path);
    crate::app_debug!("cache", "local usage cache miss for {provider_id}");
    let events = parse(&content);
    let json = serde_json::to_string(&CachedLogEventsRef {
        schema_version,
        identity_hash: None,
        events: &events,
    })?;
    storage.save_log_events(
        provider_id,
        path,
        fingerprint.size,
        fingerprint.modified_nanos,
        &json,
    )?;
    Ok(Some(events))
}

/// Event keys encode source identities, never mutable token amounts or file paths.
pub fn usage_event_key(value: &impl Serialize) -> Result<String, serde_json::Error> {
    Ok(crate::hashing::sha256_hex(&serde_json::to_vec(value)?))
}

/// Imports compatible, account-proven legacy caches before pruning and then journals
/// current usage facts. Missing/truncated files never delete journaled events.
#[allow(clippy::too_many_arguments)]
pub fn retain_log_usage<T>(
    storage: &Storage,
    provider_id: &str,
    identity_key: &str,
    identity_provider: &str,
    schema_version: u8,
    oldest_cache_schema: u8,
    paths: &[std::path::PathBuf],
    parse: impl Fn(&str) -> Vec<T>,
    event_key: impl Fn(&T) -> Result<String, serde_json::Error>,
    include: impl Fn(&T) -> bool,
) -> Result<Vec<T>, LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    retain_log_usage_with_writer(
        storage,
        provider_id,
        identity_key,
        identity_provider,
        schema_version,
        oldest_cache_schema,
        paths,
        parse,
        include,
        |events| storage.record_usage_events(provider_id, identity_key, 1, events, &event_key),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn retain_log_usage_with_evidence_merge<T>(
    storage: &Storage,
    provider_id: &str,
    identity_key: &str,
    identity_provider: &str,
    schema_version: u8,
    oldest_cache_schema: u8,
    paths: &[std::path::PathBuf],
    parse: impl Fn(&str) -> Vec<T>,
    event_key: impl Fn(&T) -> Result<String, serde_json::Error>,
    include: impl Fn(&T) -> bool,
    merge: impl Fn(&T, &T) -> Option<T>,
) -> Result<Vec<T>, LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    retain_log_usage_with_writer(
        storage,
        provider_id,
        identity_key,
        identity_provider,
        schema_version,
        oldest_cache_schema,
        paths,
        parse,
        include,
        |events| {
            storage.record_usage_events_merged(
                provider_id,
                identity_key,
                1,
                events,
                &event_key,
                &merge,
            )
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn retain_log_usage_with_writer<T>(
    storage: &Storage,
    provider_id: &str,
    identity_key: &str,
    identity_provider: &str,
    schema_version: u8,
    oldest_cache_schema: u8,
    paths: &[std::path::PathBuf],
    parse: impl Fn(&str) -> Vec<T>,
    include: impl Fn(&T) -> bool,
    write: impl Fn(&[T]) -> Result<(), StorageError>,
) -> Result<Vec<T>, LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    let record = |mut events: Vec<T>| {
        events.retain(&include);
        write(&events)
    };
    for (path, json) in
        storage.recoverable_log_events(provider_id, identity_key, identity_provider)?
    {
        if path.exists() {
            continue;
        }
        let Ok(cached) = serde_json::from_str::<CachedLogEvents<T>>(&json) else {
            continue;
        };
        if (oldest_cache_schema..=schema_version).contains(&cached.schema_version) {
            record(cached.events)?;
        }
    }
    for path in paths {
        if let Some(events) = load_or_parse_log(storage, provider_id, path, schema_version, &parse)?
        {
            record(events)?;
        }
    }
    storage.prune_log_events(provider_id, &paths.iter().cloned().collect())?;
    Ok(storage.load_usage_events(provider_id, identity_key, 1)?)
}

/// Retains guarded logs and normalizes both newly parsed and recovered events. The opener must
/// return a readable file positioned at its start, or `Ok(None)` only for a proven missing path.
/// An untrusted path or a read error must return `Err`.
/// Unstamped OMP parser caches v1–11 remain recoverable only for a proven legacy path and owner
/// (matching snapshot or explicitly unscoped). A live hit requires the current parser schema or
/// explicit compatibility for the cached events. Stamped caches carry their own owner proof
/// and are written only after retention.
#[allow(clippy::too_many_arguments)]
pub fn retain_log_usage_with_normalization<T>(
    storage: &Storage,
    provider_id: &str,
    identity_key: &str,
    identity_provider: &str,
    schema_version: u8,
    compatible_cache: impl Fn(u8, &[T]) -> bool,
    oldest_cache_schema: u8,
    paths: &[std::path::PathBuf],
    opener: impl Fn(&Path) -> io::Result<Option<File>>,
    accept_legacy_path: impl Fn(&Path) -> bool,
    prune_unlisted_stamped: bool,
    discovery_complete: bool,
    parse: impl Fn(&str) -> Vec<T>,
    normalize: impl Fn(&mut [T]),
    event_key: impl Fn(&T) -> Result<String, serde_json::Error>,
    include: impl Fn(&T) -> bool,
    merge: Option<fn(&T, &T) -> T>,
) -> Result<Vec<T>, LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    let record = |mut events: Vec<T>| {
        normalize(&mut events);
        events.retain(&include);
        if let Some(merge) = merge {
            storage.record_usage_events_with_reconciliation(
                provider_id,
                identity_key,
                1,
                &events,
                &event_key,
                &event_key,
                |_| Ok(None),
                |_, _| None,
                merge,
            )
        } else {
            storage.record_usage_events(provider_id, identity_key, 1, &events, &event_key)
        }
    };
    let identity_hash = crate::hashing::sha256_hex(identity_key.as_bytes());
    let schema_range = oldest_cache_schema..=schema_version;
    let current: HashSet<&Path> = paths.iter().map(|path| path.as_path()).collect();
    let (legacy_owner, candidates) =
        storage.guarded_log_recovery(provider_id, identity_key, identity_provider, &current)?;
    let legacy = |path: &Path| legacy_owner && accept_legacy_path(path);
    let mut complete = discovery_complete;
    let mut prunable = Vec::new();
    for (path, json) in candidates {
        let Ok(cached) = serde_json::from_str::<CachedLogEvents<T>>(&json) else {
            continue;
        };
        if !schema_range.contains(&cached.schema_version)
            || !cache_owner_matches(&cached, &identity_hash, || legacy(&path))
        {
            continue;
        }
        if prune_unlisted_stamped && cached.identity_hash.is_some() && !accept_legacy_path(&path) {
            // A retired registration no longer authorizes opening this path. Its stamped
            // parser cache is disposable because the usage facts were already retained.
            prunable.push((path, json));
            continue;
        }
        match opener(&path) {
            Ok(None) => {
                record(cached.events)?;
                crate::logging::local_usage_file_recovered(provider_id, &path);
                prunable.push((path, json));
            }
            Ok(Some(_)) => {}
            Err(_) => {
                crate::logging::local_usage_file_failed(provider_id, &path);
                complete = false;
            }
        }
    }
    for path in paths {
        let retained = match opener(path) {
            Ok(Some(file)) => retain_guarded_log(
                storage,
                provider_id,
                path,
                file,
                schema_version,
                &compatible_cache,
                &identity_hash,
                || legacy(path),
                &parse,
                record,
            )?,
            _ => false,
        };
        if retained {
            crate::logging::local_usage_file_recovered(provider_id, path);
            continue;
        }
        // Discovery overlapped a removal or a file could not be read as a single snapshot.
        // Keep its older cache and defer all pruning until a complete scan.
        crate::logging::local_usage_file_failed(provider_id, path);
        complete = false;
    }
    if complete {
        storage.prune_recovered_log_events(provider_id, &prunable)?;
    }
    // Parser-cache versions can change independently of the durable usage-fact schema.
    Ok(storage.load_usage_events(provider_id, identity_key, 1)?)
}

fn cache_owner_matches<T>(
    cached: &CachedLogEvents<T>,
    identity_hash: &str,
    legacy: impl FnOnce() -> bool,
) -> bool {
    cached
        .identity_hash
        .as_deref()
        .map_or_else(legacy, |owner| owner == identity_hash)
}

fn guarded_fingerprint(file: &File) -> Option<LogFileFingerprint> {
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    LogFileFingerprint::from_metadata(&metadata)
}

/// All checks and content reads use the caller's already opened regular file, never its path.
#[allow(clippy::too_many_arguments)]
fn retain_guarded_log<T>(
    storage: &Storage,
    provider_id: &str,
    path: &Path,
    mut file: File,
    schema_version: u8,
    compatible_cache: impl FnOnce(u8, &[T]) -> bool,
    identity_hash: &str,
    legacy: impl FnOnce() -> bool,
    parse: impl FnOnce(&str) -> Vec<T>,
    record: impl FnOnce(Vec<T>) -> Result<(), StorageError>,
) -> Result<bool, LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    let Some(fingerprint) = guarded_fingerprint(&file) else {
        return Ok(false);
    };
    let cached = storage
        .load_log_events(
            provider_id,
            path,
            fingerprint.size,
            fingerprint.modified_nanos,
        )?
        .as_deref()
        .and_then(|json| serde_json::from_str::<CachedLogEvents<T>>(json).ok())
        .filter(|cached| {
            (cached.schema_version == schema_version
                || compatible_cache(cached.schema_version, &cached.events))
                && cache_owner_matches(cached, identity_hash, legacy)
        });
    let events = if let Some(cached) = cached {
        if guarded_fingerprint(&file) != Some(fingerprint) {
            return Ok(false);
        }
        crate::app_debug!("cache", "local usage cache hit for {provider_id}");
        if cached.identity_hash.is_some() {
            record(cached.events)?;
            return Ok(true);
        }
        // A compatible, proven live legacy hit can be stamped without rereading the log.
        cached.events
    } else {
        let mut content = String::new();
        let read = (&mut file)
            .take(fingerprint.size.saturating_add(1))
            .read_to_string(&mut content);
        if !matches!(read, Ok(bytes) if bytes as u64 == fingerprint.size)
            || guarded_fingerprint(&file) != Some(fingerprint)
        {
            return Ok(false);
        }
        crate::app_debug!("cache", "local usage cache miss for {provider_id}");
        parse(&content)
    };
    let json = serde_json::to_string(&CachedLogEventsRef {
        schema_version,
        identity_hash: Some(identity_hash),
        events: &events,
    })?;
    // Commit the facts before publishing the disposable cache. If this write fails, a
    // subsequent scan can safely reparse; a stamp must never be the only copy of the facts.
    record(events)?;
    storage.save_log_events(
        provider_id,
        path,
        fingerprint.size,
        fingerprint.modified_nanos,
        &json,
    )?;
    Ok(true)
}

/// Opt-in merge before any durable key can overwrite a fuller log copy.
/// Other providers keep replacement semantics, including corrected prices.
#[allow(clippy::too_many_arguments)]
pub fn retain_log_usage_with_merge<T>(
    storage: &Storage,
    provider_id: &str,
    identity_key: &str,
    identity_provider: &str,
    schema_version: u8,
    oldest_cache_schema: u8,
    paths: &[std::path::PathBuf],
    parse: impl Fn(&str) -> Vec<T>,
    event_key: impl Fn(&T) -> Result<String, serde_json::Error>,
    ownership_key: impl Fn(&T) -> Result<String, serde_json::Error>,
    legacy_key: impl Fn(&T) -> Result<Option<String>, serde_json::Error>,
    reclassify: impl Fn(&T, &T, &[T]) -> Option<T>,
    merge: impl Fn(&T, &T) -> T,
) -> Result<Vec<T>, LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    let mut events = Vec::new();
    for (path, json) in
        storage.recoverable_log_events(provider_id, identity_key, identity_provider)?
    {
        if path.exists() {
            continue;
        }
        let Ok(cached) = serde_json::from_str::<CachedLogEvents<T>>(&json) else {
            continue;
        };
        if (oldest_cache_schema..=schema_version).contains(&cached.schema_version) {
            events.extend(cached.events);
        }
    }
    for path in paths {
        if let Some(parsed) = load_or_parse_log(storage, provider_id, path, schema_version, &parse)?
        {
            events.extend(parsed);
        }
    }
    storage.record_usage_events_with_reconciliation(
        provider_id,
        identity_key,
        1,
        &events,
        event_key,
        ownership_key,
        legacy_key,
        |existing, incoming| reclassify(existing, incoming, &events),
        merge,
    )?;
    storage.prune_log_events(provider_id, &paths.iter().cloned().collect())?;
    Ok(storage.load_usage_events(provider_id, identity_key, 1)?)
}

/// Keeps provider quotas usable when supplementary local history cannot be refreshed. A prior
/// persisted history is reused when available; otherwise the provider still returns its live data
/// with an explicit warning instead of failing the entire refresh.
pub fn scan_or_cached_usage<E>(
    storage: &Storage,
    provider_id: &str,
    identity: super::CacheIdentity<'_>,
    provider_name: &str,
    scan: impl FnOnce() -> Result<UsageHistory, E>,
    warnings: &mut Vec<String>,
) -> UsageHistory {
    match scan() {
        Ok(usage) => usage,
        Err(_) => {
            let tag = format!("plugin:{provider_id}");
            crate::app_warn!(
                &tag,
                "local usage history could not be refreshed; keeping live provider data"
            );
            warnings.push(format!(
                "Local {provider_name} usage history could not be refreshed; cached history is shown when available."
            ));
            storage
                .load_snapshot_for_identity(provider_id, identity)
                .ok()
                .flatten()
                .map(|snapshot| snapshot.usage)
                .unwrap_or_default()
        }
    }
}

fn system_time_nanos(value: SystemTime) -> i64 {
    match value.duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration.as_secs() as i64)
            .saturating_mul(1_000_000_000)
            .saturating_add(i64::from(duration.subsec_nanos())),
        Err(error) => {
            let duration = error.duration();
            (duration.as_secs() as i64)
                .saturating_mul(1_000_000_000)
                .saturating_add(i64::from(duration.subsec_nanos()))
                .saturating_neg()
        }
    }
}

/// Parses the timestamp variants emitted by provider CLIs on different operating systems and sync
/// paths. Calendar bucketing remains device-local after this returns a single absolute UTC instant.
pub fn parse_log_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let mut value = raw.trim().to_owned();
    if value.is_empty() {
        return None;
    }
    if value.ends_with(" UTC") {
        value.truncate(value.len() - 4);
        value.push('Z');
    }
    if value.as_bytes().get(10) == Some(&b' ') {
        value.replace_range(10..11, "T");
    }
    normalize_fraction(&mut value);
    if value.len() >= 19 && !has_timezone(&value) {
        value.push('Z');
    }
    DateTime::parse_from_rfc3339(&value)
        .ok()
        .map(|timestamp| timestamp.to_utc())
}

fn normalize_fraction(value: &mut String) {
    if value.as_bytes().get(19) != Some(&b'.') {
        return;
    }
    let fraction_end = value[20..]
        .find(['Z', '+', '-'])
        .map(|index| index + 20)
        .unwrap_or(value.len());
    if fraction_end == 20
        || !value.as_bytes()[20..fraction_end]
            .iter()
            .all(u8::is_ascii_digit)
    {
        return;
    }
    let digits = fraction_end - 20;
    if digits > 3 {
        value.replace_range(23..fraction_end, "");
    } else if digits < 3 {
        value.insert_str(fraction_end, &"0".repeat(3 - digits));
    }
}

fn has_timezone(value: &str) -> bool {
    let suffix = value.get(19..).unwrap_or_default();
    suffix.ends_with('Z') || suffix.rfind(['+', '-']).is_some()
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fs};

    use chrono::{TimeZone, Utc};
    use tempfile::tempdir;

    use super::{load_or_parse_log, parse_log_timestamp, scan_or_cached_usage, LogFileFingerprint};
    use crate::{
        models::{DailyUsage, ProviderSnapshot, UsageHistory},
        storage::Storage,
    };

    fn cached_usage() -> UsageHistory {
        UsageHistory {
            daily: vec![DailyUsage {
                date: "2026-07-18".into(),
                tokens: 42,
                estimated_cost_usd: Some(0.5),
                estimate_complete: true,
            }],
            ..UsageHistory::default()
        }
    }

    fn codex_snapshot(usage: UsageHistory) -> ProviderSnapshot {
        ProviderSnapshot {
            provider_id: "codex".into(),
            plan: None,
            quotas: Vec::new(),
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage,
            warnings: Vec::new(),
            refreshed_at: Utc::now(),
        }
    }

    #[test]
    fn timestamp_variants_resolve_to_the_same_absolute_instant() {
        let expected = Utc.with_ymd_and_hms(2026, 7, 15, 9, 30, 45).unwrap()
            + chrono::Duration::milliseconds(123);
        for value in [
            "2026-07-15T09:30:45.123Z",
            " 2026-07-15 09:30:45.123456 UTC ",
            "2026-07-15T09:30:45.123",
            "2026-07-15T12:30:45.123+03:00",
            "2026-07-15T02:30:45.123-07:00",
        ] {
            assert_eq!(parse_log_timestamp(value), Some(expected), "value: {value}");
        }
    }

    #[test]
    fn timestamp_parser_rejects_non_timestamp_text() {
        assert_eq!(parse_log_timestamp(""), None);
        assert_eq!(parse_log_timestamp("tomorrow"), None);
    }

    #[test]
    fn unchanged_files_reuse_cache_and_schema_changes_reparse() {
        let directory = tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap();
        let path = directory.path().join("session.jsonl");
        fs::write(&path, "first").unwrap();
        let parses = Cell::new(0);
        let parse = |content: &str| {
            parses.set(parses.get() + 1);
            vec![content.to_owned()]
        };

        assert_eq!(
            load_or_parse_log(&storage, "test", &path, 1, parse).unwrap(),
            Some(vec!["first".to_owned()])
        );
        assert_eq!(
            load_or_parse_log(&storage, "test", &path, 1, parse).unwrap(),
            Some(vec!["first".to_owned()])
        );
        assert_eq!(parses.get(), 1);
        load_or_parse_log(&storage, "test", &path, 2, parse).unwrap();
        assert_eq!(parses.get(), 2);
    }

    #[test]
    fn guarded_cache_stamp_requires_committed_usage_facts() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("ledger.db");
        let storage = Storage::open(&database).unwrap();
        let conn = rusqlite::Connection::open(database).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_test_fact BEFORE INSERT ON local_usage_events
             BEGIN SELECT RAISE(ABORT, 'test retention failure'); END;",
        )
        .unwrap();
        let path = directory.path().join("guarded.jsonl");
        fs::write(&path, "new").unwrap();
        let fingerprint = LogFileFingerprint::from_metadata(&fs::metadata(&path).unwrap()).unwrap();
        let read_cache = || {
            storage
                .load_log_events("test", &path, fingerprint.size, fingerprint.modified_nanos)
                .unwrap()
        };
        for previous in [None, Some(r#"{"schema_version":1,"events":["legacy"]}"#)] {
            if let Some(legacy) = previous {
                storage
                    .save_log_events(
                        "test",
                        &path,
                        fingerprint.size,
                        fingerprint.modified_nanos,
                        legacy,
                    )
                    .unwrap();
            }
            let result = super::retain_guarded_log(
                &storage,
                "test",
                &path,
                fs::File::open(&path).unwrap(),
                1,
                |_, _| false,
                "stamp",
                || true,
                |content| vec![content.to_owned()],
                |events| {
                    storage.record_usage_events("test", "owner", 1, &events, super::usage_event_key)
                },
            );
            assert!(matches!(result, Err(super::LogCacheError::Storage(_))));
            assert_eq!(read_cache().as_deref(), previous);
        }
    }

    #[test]
    fn unreadable_text_removes_stale_cache_and_retries_later() {
        let directory = tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap();
        let path = directory.path().join("session.jsonl");
        fs::write(&path, [0xff, 0xfe]).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        let fingerprint = LogFileFingerprint::from_metadata(&metadata).unwrap();
        storage
            .save_log_events(
                "test",
                &path,
                fingerprint.size,
                fingerprint.modified_nanos.saturating_sub(1),
                r#"{"schema_version":1,"events":["stale"]}"#,
            )
            .unwrap();

        assert_eq!(
            load_or_parse_log::<String>(&storage, "test", &path, 1, |_| Vec::new()).unwrap(),
            None
        );
        assert_eq!(
            storage
                .load_log_events(
                    "test",
                    &path,
                    fingerprint.size,
                    fingerprint.modified_nanos.saturating_sub(1),
                )
                .unwrap(),
            None
        );

        fs::write(&path, "recovered").unwrap();
        assert_eq!(
            load_or_parse_log(&storage, "test", &path, 1, |content| {
                vec![content.to_owned()]
            })
            .unwrap(),
            Some(vec!["recovered".to_owned()])
        );
    }

    #[test]
    fn failed_scan_keeps_cached_history_without_hiding_live_provider_data() {
        let directory = tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap();
        let cached_usage = cached_usage();
        storage
            .save_snapshot(&codex_snapshot(cached_usage.clone()))
            .unwrap();
        let mut warnings = Vec::new();

        let usage = scan_or_cached_usage(
            &storage,
            "codex",
            crate::providers::CacheIdentity::Unscoped,
            "Codex",
            || Err::<UsageHistory, ()>(()),
            &mut warnings,
        );

        assert_eq!(usage, cached_usage);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("Codex"));
    }

    #[test]
    fn failed_scan_does_not_reuse_history_from_a_different_account() {
        let directory = tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap();
        let cached_usage = cached_usage();
        storage
            .save_snapshot_for_identity(&codex_snapshot(cached_usage.clone()), Some("account-a"))
            .unwrap();

        let mut warnings = Vec::new();
        let other_account = scan_or_cached_usage(
            &storage,
            "codex",
            crate::providers::CacheIdentity::Resolved("account-b"),
            "Codex",
            || Err::<UsageHistory, ()>(()),
            &mut warnings,
        );
        let same_account = scan_or_cached_usage(
            &storage,
            "codex",
            crate::providers::CacheIdentity::Resolved("account-a"),
            "Codex",
            || Err::<UsageHistory, ()>(()),
            &mut warnings,
        );
        let unresolved_account = scan_or_cached_usage(
            &storage,
            "codex",
            crate::providers::CacheIdentity::Unresolved,
            "Codex",
            || Err::<UsageHistory, ()>(()),
            &mut warnings,
        );

        assert_eq!(other_account, UsageHistory::default());
        assert_eq!(same_account, cached_usage);
        assert_eq!(unresolved_account, same_account);
    }
}
