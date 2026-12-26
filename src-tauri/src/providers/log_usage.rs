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

mod strict_fields;
pub(super) use strict_fields::parse_omp_json;

pub(super) fn parse_usage_json(line: &str) -> serde_json::Result<serde_json::Value> {
    serde_json::from_str::<strict_fields::Record>(line).map(|record| record.0)
}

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

/// A shared parser cache is not an account ledger. Only an unscoped, compatible
/// cache may supply events to a device-local consumer.
pub(super) fn unscoped_cached_events<T: DeserializeOwned>(
    json: &str,
    schemas: std::ops::RangeInclusive<u8>,
) -> Option<Vec<T>> {
    let cached: CachedLogEvents<T> = serde_json::from_str(json).ok()?;
    (schemas.contains(&cached.schema_version)
        && cached
            .identity_hash
            .as_deref()
            .is_none_or(|owner| owner == crate::hashing::sha256_hex(b"")))
    .then_some(cached.events)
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
    Ok(parse_log_snapshot(
        storage,
        provider_id,
        path,
        schema_version,
        schema_version,
        |content| (parse(content), true),
    )?
    .map(|(events, _)| events))
}

fn parse_log_snapshot<T: Serialize + DeserializeOwned>(
    storage: &Storage,
    provider_id: &str,
    path: &Path,
    schema_version: u8,
    live_min_schema: u8,
    parse: impl FnOnce(&str) -> (Vec<T>, bool),
) -> Result<Option<(Vec<T>, bool)>, LogCacheError> {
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
        .filter(|cached| (live_min_schema..=schema_version).contains(&cached.schema_version))
        .map(|cached| cached.events)
    {
        crate::logging::local_usage_file_recovered(provider_id, path);
        crate::app_debug!("cache", "local usage cache hit for {provider_id}");
        return Ok(Some((events, true)));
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
    let (events, complete) = parse(&content);
    if !complete
        || fs::metadata(path)
            .ok()
            .as_ref()
            .and_then(LogFileFingerprint::from_metadata)
            != Some(fingerprint)
    {
        return Ok(Some((events, false)));
    }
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
    Ok(Some((events, true)))
}

// Older receipts could lose conflicting request or pricing evidence.
// Re-read live files without changing the envelope shared with other cards.
pub(super) const PI_CODEX_PARSER: u8 = 10;

/// The shared pi envelope may have been populated by another card. It is
/// never proof that the Codex rows have reached this account's journal.
pub(super) fn retain_pi_log<T: Serialize>(
    storage: &Storage,
    path: &Path,
    owner: &str,
    schema_version: u8,
    pending: &mut Vec<(i64, i64)>,
    parse: impl FnOnce(&str, &mut Vec<(i64, i64)>) -> (Vec<T>, bool),
    record: impl FnOnce(&mut Vec<T>) -> Result<(), StorageError>,
) -> Result<bool, LogCacheError> {
    let failed = || {
        crate::logging::local_usage_file_failed("pi", path);
        Ok(false)
    };
    let Some((file, fp)) = File::open(path)
        .ok()
        .and_then(|file| guarded_fingerprint(&file).map(|fp| (file, fp)))
    else {
        return failed();
    };
    let stamp = guarded_file_stamp(&file, fp);
    let stable = || {
        guarded_fingerprint(&file) == Some(fp)
            && stamp.is_none_or(|expected| guarded_file_stamp(&file, fp) == Some(expected))
    };
    if let Some(stamp) = &stamp {
        if storage.pi_receipt_matches(path, owner, PI_CODEX_PARSER, stamp)? {
            if !stable() {
                return failed();
            }
            crate::logging::local_usage_file_recovered("pi", path);
            return Ok(true);
        }
    }

    let Some(content) = read_guarded_log(&file, fp) else {
        return failed();
    };
    let before = pending.len();
    let (mut events, complete) = parse(&content, pending);
    if !stable() {
        return failed();
    }
    crate::logging::local_usage_file_recovered("pi", path);
    // In-flight activity has no durable usage row yet. Even a structurally
    // clean scan must re-read it until the turn actually closes.
    if !complete || pending.len() != before {
        record(&mut events)?;
        return Ok(complete);
    }

    let count = events.len();
    let json = serde_json::to_string(&CachedLogEventsRef {
        schema_version,
        identity_hash: None,
        events: &events,
    })?;
    record(&mut events)?;
    if let Some(stamp) = stamp {
        storage.publish_pi_log(
            path,
            owner,
            PI_CODEX_PARSER,
            (fp.size, fp.modified_nanos),
            &stamp,
            &json,
            events.len() != count,
        )?;
    } else {
        storage.save_log_events("pi", path, fp.size, fp.modified_nanos, &json)?;
    }
    Ok(true)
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
        schema_version,
        oldest_cache_schema,
        paths,
        |content| (parse(content), true),
        include,
        false,
        |events| storage.record_usage_events(provider_id, identity_key, 1, events, &event_key),
    )
    .map(|(events, _)| events)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn retain_log_usage_with_evidence_merge<T>(
    storage: &Storage,
    provider_id: &str,
    identity_key: &str,
    identity_provider: &str,
    schema_version: u8,
    live_min_schema: u8,
    oldest_cache_schema: u8,
    paths: &[std::path::PathBuf],
    parse: impl Fn(&str) -> (Vec<T>, bool),
    event_key: impl Fn(&T) -> Result<String, serde_json::Error>,
    include: impl Fn(&T) -> bool,
    merge: impl Fn(&T, &T) -> Option<T>,
) -> Result<(Vec<T>, bool), LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    retain_log_usage_with_writer(
        storage,
        provider_id,
        identity_key,
        identity_provider,
        schema_version,
        live_min_schema,
        oldest_cache_schema,
        paths,
        parse,
        include,
        true,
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
    live_min_schema: u8,
    oldest_cache_schema: u8,
    paths: &[std::path::PathBuf],
    parse: impl Fn(&str) -> (Vec<T>, bool),
    include: impl Fn(&T) -> bool,
    shared_cache: bool,
    write: impl Fn(&[T]) -> Result<(), StorageError>,
) -> Result<(Vec<T>, bool), LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    let record = |mut events: Vec<T>| {
        events.retain(&include);
        write(&events)
    };
    let mut complete = true;
    let mut consumed = Vec::new();
    for (path, json) in
        storage.recoverable_log_events(provider_id, identity_key, identity_provider)?
    {
        match path.try_exists() {
            Ok(true) => continue,
            Ok(false) => {}
            Err(_) => {
                complete = false;
                continue;
            }
        }
        let Ok(cached) = serde_json::from_str::<CachedLogEvents<T>>(&json) else {
            complete = false;
            continue;
        };
        if (oldest_cache_schema..=schema_version).contains(&cached.schema_version) {
            // A pi file can contain different cards with different owners. Do not
            // prune another card's only recoverable copy when this card runs first.
            if shared_cache && cached.events.iter().all(&include) {
                consumed.push((path, json));
            }
            record(cached.events)?;
        } else {
            complete = false;
        }
    }
    for path in paths {
        if let Some((events, parsed)) = parse_log_snapshot(
            storage,
            provider_id,
            path,
            schema_version,
            live_min_schema,
            &parse,
        )? {
            complete &= parsed;
            record(events)?;
        } else {
            complete = false;
        }
    }
    if shared_cache {
        storage.prune_recovered_log_events(provider_id, &consumed)?;
    } else {
        storage.prune_log_events(provider_id, &paths.iter().cloned().collect())?;
    }
    Ok((
        storage.load_usage_events(provider_id, identity_key, 1)?,
        complete,
    ))
}

/// Per-snapshot evidence that cannot be reconstructed from metered rows.
/// Links contain digests, never raw request IDs or message payloads.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct JournalSummary {
    pub incomplete: bool,
    pub unverified_clock: bool,
    pub clock_matches: bool,
    pub earliest_ms: i64,
    pub latest_ms: i64,
    pub modified_ms: i64,
    #[serde(skip)]
    pub cache_hit: bool,
    pub activity: Vec<(i64, i64)>,
    pub links: Vec<(i64, i64, String)>,
    // Committed with the checked snapshot, not part of the receipt payload.
    #[serde(skip)]
    pub images: Vec<(String, i64, i64)>,
}

/// Retains guarded logs and normalizes both newly parsed and recovered events. The opener must
/// return a readable file positioned at its start, or `Ok(None)` only for a proven missing path.
/// An untrusted path or a read error must return `Err`.
/// Unstamped OMP parser caches v1–11 remain recoverable only for a proven legacy path and owner
/// (matching snapshot or explicitly unscoped). A live hit requires the current parser schema or
/// explicit compatibility for the cached events. Stamped caches carry their own owner proof
/// and are written only after retention.
#[allow(clippy::too_many_arguments)]
pub(super) fn retain_log_usage_with_normalization<T>(
    storage: &Storage,
    provider_id: &str,
    identity_key: &str,
    identity_provider: &str,
    schema_version: u8,
    compatible_cache: impl Fn(u8, &[T]) -> bool + Sync,
    oldest_cache_schema: u8,
    paths: &[std::path::PathBuf],
    opener: impl Fn(&Path) -> io::Result<Option<File>> + Sync,
    accept_legacy_path: impl Fn(&Path) -> bool + Sync,
    prune_unlisted_stamped: bool,
    discovery_complete: bool,
    parse: impl Fn(&Path, &str) -> Result<(Vec<T>, JournalSummary), StorageError> + Sync,
    mut replay: impl FnMut(&Path, JournalSummary),
    normalize: impl Fn(&Path, &mut Vec<T>) -> Result<(), StorageError>,
    event_key: impl Fn(&T) -> Result<String, serde_json::Error>,
    include: impl Fn(&T) -> bool,
    merge: Option<fn(&T, &T) -> T>,
) -> Result<bool, LogCacheError>
where
    T: Serialize + DeserializeOwned + Send,
{
    let record = |path: &Path, events: &mut Vec<T>| {
        normalize(path, events)?;
        events.retain(&include);
        if let Some(merge) = merge {
            storage.record_usage_events_merged(
                provider_id,
                identity_key,
                1,
                events,
                &event_key,
                |incoming, retained| Some(merge(retained, incoming)),
            )
        } else {
            storage.record_usage_events(provider_id, identity_key, 1, events, &event_key)
        }
    };
    let identity_hash = crate::hashing::sha256_hex(identity_key.as_bytes());
    let schema_range = oldest_cache_schema..=schema_version;
    let current: HashSet<&Path> = paths.iter().map(|path| path.as_path()).collect();
    let (legacy_owner, candidates) = storage.unlisted_guarded_logs(
        provider_id,
        identity_key,
        identity_provider,
        &identity_hash,
        &current,
    )?;
    let legacy = |path: &Path| legacy_owner && accept_legacy_path(path);
    let mut complete = discovery_complete;
    let mut prunable = Vec::new();
    let mut retired = Vec::new();
    for (path, receipt) in candidates {
        let authorized = accept_legacy_path(&path);
        if prune_unlisted_stamped && !authorized {
            // A revoked registration cannot authorize any read. Only a
            // receipt proves the disposable cache has already been retained.
            if let Some(serial) = receipt {
                retired.push(serial);
            }
            continue;
        }
        let legacy_payload = if receipt.is_some() {
            None
        } else {
            let Some(json) = storage.guarded_log_payload(provider_id, &path, None, |json| {
                cache_header_matches(
                    json,
                    Some(&identity_hash),
                    legacy_owner && authorized,
                    &schema_range,
                )
                .unwrap_or_else(|_| {
                    complete = false;
                    false
                })
            })?
            else {
                continue;
            };
            Some(json)
        };
        match opener(&path) {
            Ok(None) => {
                crate::logging::local_usage_file_recovered(provider_id, &path);
                if let Some(serial) = receipt {
                    retired.push(serial);
                } else if let Some(json) = legacy_payload {
                    let Ok(mut cached) = serde_json::from_str::<CachedLogEvents<T>>(&json) else {
                        complete = false;
                        continue;
                    };
                    record(&path, &mut cached.events)?;
                    prunable.push((path, json));
                }
            }
            Ok(Some(_)) => {}
            Err(_) => {
                crate::logging::local_usage_file_failed(provider_id, &path);
                complete = false;
            }
        }
    }
    let read = |path: &Path| match opener(path) {
        Ok(Some(file)) => read_guarded_snapshot(
            storage,
            provider_id,
            path,
            file,
            schema_version,
            &compatible_cache,
            &identity_hash,
            || legacy(path),
            |content| parse(path, content),
        ),
        _ => Ok(None),
    };
    let mut commit = |path: &Path, snapshot: Option<GuardedLog<T>>| -> Result<(), LogCacheError> {
        if let Some(snapshot) = snapshot {
            let summary = snapshot.commit(
                storage,
                provider_id,
                path,
                schema_version,
                &identity_hash,
                |events, images| {
                    storage.record_omp_images(identity_key, images)?;
                    record(path, events)
                },
            )?;
            replay(path, summary);
            crate::logging::local_usage_file_recovered(provider_id, path);
        } else {
            // Only missing, unreadable or unstable snapshots block pruning.
            crate::logging::local_usage_file_failed(provider_id, path);
            complete = false;
        }
        Ok(())
    };
    // Concurrent reads and parsing, but a single ordered writer: neither
    // duplicate ownership nor merge order may depend on worker scheduling.
    // Each lane holds only a few parsed results, never queued file contents.
    let readers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(6)
        .min(paths.len().div_ceil(64));
    if readers <= 1 {
        for path in paths {
            commit(path, read(path)?)?;
        }
    } else {
        std::thread::scope(|scope| -> Result<(), LogCacheError> {
            let mut lanes = Vec::with_capacity(readers);
            let read = &read;
            for lane in 0..readers {
                let (tx, rx) = std::sync::mpsc::sync_channel(4);
                scope.spawn(move || {
                    for path in paths.iter().skip(lane).step_by(readers) {
                        if tx.send(read(path)).is_err() {
                            break;
                        }
                    }
                });
                lanes.push(rx);
            }
            for (path, lane) in paths.iter().zip(lanes.iter().cycle()) {
                commit(path, lane.recv().map_err(|_| StorageError::Poisoned)??)?;
            }
            Ok(())
        })?;
    }
    if complete {
        storage.prune_recovered_log_events(provider_id, &prunable)?;
        storage.prune_omp_receipts(&retired)?;
    }
    Ok(complete)
}

// Read just the envelope for a legacy recovery candidate. Unknown fields,
// including the entire event vector, are skipped by the deserializer.
fn cache_header_matches(
    json: &str,
    identity_hash: Option<&str>,
    legacy: bool,
    schemas: &std::ops::RangeInclusive<u8>,
) -> Result<bool, serde_json::Error> {
    #[derive(Deserialize)]
    struct Header<'a> {
        schema_version: u8,
        #[serde(borrow)]
        identity_hash: Option<&'a str>,
    }
    serde_json::from_str::<Header<'_>>(json).map(|header| {
        schemas.contains(&header.schema_version)
            && header
                .identity_hash
                .map_or(legacy, |owner| Some(owner) == identity_hash)
    })
}

/// A replace can preserve both length and mtime. Include the identity and
/// change time of the same checked handle, never metadata from its path.
pub(super) fn guarded_file_stamp(file: &File, fp: LogFileFingerprint) -> Option<[u8; 48]> {
    let mut stamp = [0; 48];
    stamp[..8].copy_from_slice(&fp.size.to_le_bytes());
    stamp[8..16].copy_from_slice(&fp.modified_nanos.to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata().ok()?;
        stamp[16..24].copy_from_slice(&metadata.dev().to_le_bytes());
        stamp[24..32].copy_from_slice(&metadata.ino().to_le_bytes());
        stamp[32..40].copy_from_slice(&metadata.ctime().to_le_bytes());
        stamp[40..].copy_from_slice(&metadata.ctime_nsec().to_le_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO, FILE_ID_INFO,
        };
        let mut id = FILE_ID_INFO::default();
        let mut times = FILE_BASIC_INFO::default();
        // SAFETY: both information classes have a matching, writable fixed-size
        // buffer and the checked file owns the handle through both calls.
        let success = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileIdInfo,
                std::ptr::from_mut(&mut id).cast(),
                std::mem::size_of_val(&id) as u32,
            ) != 0
                && GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    std::ptr::from_mut(&mut times).cast(),
                    std::mem::size_of_val(&times) as u32,
                ) != 0
        };
        if !success {
            return None;
        }
        stamp[16..24].copy_from_slice(&id.VolumeSerialNumber.to_le_bytes());
        stamp[24..40].copy_from_slice(&id.FileId.Identifier);
        stamp[40..].copy_from_slice(&times.ChangeTime.to_le_bytes());
    }
    Some(stamp)
}

pub(super) fn guarded_fingerprint(file: &File) -> Option<LogFileFingerprint> {
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    LogFileFingerprint::from_metadata(&metadata)
}

/// Read exactly the checked size from the same open handle. Growth, truncation,
/// invalid UTF-8 or a metadata change invalidates the snapshot.
pub(super) fn read_guarded_log(mut file: &File, fingerprint: LogFileFingerprint) -> Option<String> {
    let mut content = String::new();
    let bytes = (&mut file)
        .take(fingerprint.size.saturating_add(1))
        .read_to_string(&mut content)
        .ok()?;
    (bytes as u64 == fingerprint.size && guarded_fingerprint(file) == Some(fingerprint))
        .then_some(content)
}

enum GuardedLog<T> {
    Hit(JournalSummary),
    Owned(Vec<T>),
    Parsed(Vec<T>, JournalSummary, LogFileFingerprint, Option<[u8; 48]>),
}

/// All checks and content reads use the caller's already opened regular file, never its path.
#[allow(clippy::too_many_arguments)]
fn read_guarded_snapshot<T>(
    storage: &Storage,
    provider_id: &str,
    path: &Path,
    file: File,
    schema_version: u8,
    compatible_cache: impl FnOnce(u8, &[T]) -> bool,
    identity_hash: &str,
    legacy: impl FnOnce() -> bool,
    parse: impl FnOnce(&str) -> Result<(Vec<T>, JournalSummary), StorageError>,
) -> Result<Option<GuardedLog<T>>, LogCacheError>
where
    T: Serialize + DeserializeOwned,
{
    let Some(fingerprint) = guarded_fingerprint(&file) else {
        return Ok(None);
    };
    let stamp = if provider_id == "omp" {
        guarded_file_stamp(&file, fingerprint)
    } else {
        None
    };
    let stable = || {
        guarded_fingerprint(&file) == Some(fingerprint)
            && stamp.is_none_or(|expected| guarded_file_stamp(&file, fingerprint) == Some(expected))
    };
    let receipt = match stamp.as_ref() {
        Some(stamp) => storage.omp_receipt(path, identity_hash, schema_version, stamp)?,
        None => None,
    };
    if let Some(mut summary) = receipt
        .as_ref()
        .and_then(Option::as_deref)
        .and_then(|json| serde_json::from_str::<JournalSummary>(json).ok())
    {
        // Use the mtime from the same handle as the verified fingerprint.
        summary.modified_ms = fingerprint.modified_nanos / 1_000_000;
        return Ok(stable().then_some(GuardedLog::Hit(summary)));
    }
    // A mismatched receipt proves a changed source, even for equal size/mtime.
    // An old stamp without a receipt does not prove the current file's identity.
    // Keep the existing owner/path gate for recoverable unstamped parser caches.
    let cached = if receipt.is_none() {
        let allow_legacy = legacy();
        let allowed_owner = (provider_id != "omp").then_some(identity_hash);
        let versions = if provider_id == "omp" {
            schema_version..=schema_version
        } else {
            0..=u8::MAX
        };
        if !allow_legacy && allowed_owner.is_none() {
            None
        } else {
            storage
                .guarded_log_payload(
                    provider_id,
                    path,
                    Some((fingerprint.size, fingerprint.modified_nanos)),
                    |json| {
                        cache_header_matches(json, allowed_owner, allow_legacy, &versions)
                            .unwrap_or(false)
                    },
                )?
                .as_deref()
                .and_then(|json| serde_json::from_str::<CachedLogEvents<T>>(json).ok())
                .filter(|cached| {
                    (cached.schema_version == schema_version
                        || compatible_cache(cached.schema_version, &cached.events))
                        && (provider_id != "omp" || cached.identity_hash.is_none())
                })
        }
    } else {
        None
    };
    let (events, mut summary) = if let Some(cached) = cached {
        if !stable() {
            return Ok(None);
        }
        crate::app_debug!("cache", "local usage cache hit for {provider_id}");
        if cached.identity_hash.is_some() {
            return Ok(Some(GuardedLog::Owned(cached.events)));
        }
        // Legacy facts are recoverable, but their envelope does not attest
        // to silence. Obtain activity from the same checked file.
        let Some(content) = read_guarded_log(&file, fingerprint) else {
            return Ok(None);
        };
        (cached.events, parse(&content)?.1)
    } else {
        let Some(content) = read_guarded_log(&file, fingerprint) else {
            return Ok(None);
        };
        crate::app_debug!("cache", "local usage cache miss for {provider_id}");
        parse(&content)?
    };
    if !stable() {
        return Ok(None);
    }
    // A filesystem clock alone cannot date a damaged journal.
    summary.modified_ms = fingerprint.modified_nanos / 1_000_000;
    Ok(Some(GuardedLog::Parsed(
        events,
        summary,
        fingerprint,
        stamp,
    )))
}

impl<T: Serialize> GuardedLog<T> {
    fn commit(
        self,
        storage: &Storage,
        provider_id: &str,
        path: &Path,
        schema_version: u8,
        identity_hash: &str,
        record: impl FnOnce(&mut Vec<T>, &[(String, i64, i64)]) -> Result<(), StorageError>,
    ) -> Result<JournalSummary, LogCacheError> {
        let (mut events, summary, fingerprint, stamp) = match self {
            Self::Hit(mut summary) => {
                summary.cache_hit = true;
                return Ok(summary);
            }
            Self::Owned(mut events) => {
                record(&mut events, &[])?;
                return Ok(JournalSummary::default());
            }
            Self::Parsed(events, summary, fingerprint, stamp) => {
                (events, summary, fingerprint, stamp)
            }
        };
        record(&mut events, &summary.images)?;
        if provider_id == "omp" && stamp.is_none() {
            return Ok(summary);
        }
        let json = serde_json::to_string(&CachedLogEventsRef {
            schema_version,
            identity_hash: Some(identity_hash),
            events: &events,
        })?;
        if let Some(stamp) = stamp {
            storage.publish_omp_log(
                path,
                identity_hash,
                schema_version,
                (fingerprint.size, fingerprint.modified_nanos),
                &stamp,
                &json,
                &serde_json::to_string(&summary)?,
            )?;
        } else {
            storage.save_log_events(
                provider_id,
                path,
                fingerprint.size,
                fingerprint.modified_nanos,
                &json,
            )?;
        }
        Ok(summary)
    }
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
                .map(|snapshot| {
                    let mut history = snapshot.usage;
                    if super::supports_codex_credits(provider_id) {
                        // The new live quota may already be in another generation.
                        // Only closed, explicitly dated history can be reused.
                        if let Some(basis) = history.credit_usage.as_deref_mut() {
                            basis.weekly_cycle = None;
                            basis.weekly_cycles.retain(|cycle| cycle.ended_at.is_some());
                        }
                        history.weekly_cycle = None;
                        history
                            .weekly_cycles
                            .retain(|cycle| cycle.ended_at.is_some());
                    }
                    history
                })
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

pub(super) fn has_timezone(value: &str) -> bool {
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
            let snapshot = super::read_guarded_snapshot(
                &storage,
                "test",
                &path,
                fs::File::open(&path).unwrap(),
                1,
                |_, _| false,
                "stamp",
                || true,
                |content| Ok((vec![content.to_owned()], super::JournalSummary::default())),
            )
            .unwrap()
            .unwrap();
            let result = snapshot.commit(&storage, "test", &path, 1, "stamp", |events, _| {
                storage.record_usage_events("test", "owner", 1, events, super::usage_event_key)
            });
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
        let mut previous = cached_usage.clone();
        previous.weekly_cycle = Some(
            serde_json::from_value(serde_json::json!({
                "tokens":12,"estimatedCostUsd":5,"estimatedLimitUsd":10,"estimateComplete":true
            }))
            .unwrap(),
        );
        previous.credit_usage = Some(Box::new(previous.clone()));
        storage.save_snapshot(&codex_snapshot(previous)).unwrap();
        let mut warnings = Vec::new();

        let usage = scan_or_cached_usage(
            &storage,
            "codex",
            crate::providers::CacheIdentity::Unscoped,
            "Codex",
            || Err::<UsageHistory, ()>(()),
            &mut warnings,
        );

        assert_eq!(usage.daily, cached_usage.daily);
        assert!(usage.weekly_cycle.is_none());
        assert!(usage.credit_usage.unwrap().weekly_cycle.is_none());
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
