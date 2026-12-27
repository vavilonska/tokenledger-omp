use std::{
    borrow::Cow,
    collections::HashSet,
    fs::File,
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    hashing::sha256_hex,
    pricing::TokenBreakdown,
    providers::log_usage::{usage_event_key, LogCacheError, LogFileFingerprint},
    storage::Storage,
};

use super::{
    local_usage::{safe_model_name, LocalEvent, Observations},
    statusline::{LocalDirectory, SnapshotError},
};

#[path = "native_generation.rs"]
mod generation;
#[path = "native_sqlite.rs"]
mod sqlite;

const PROVIDER_ID: &str = "antigravity";
// Native transcripts have no attested account identity; this is device-local history.
const IDENTITY_KEY: &str = "";
const LEDGER_SCHEMA: u8 = 1;
// The parse cache is only a receipt for a committed ledger batch, never source text or paths.
// Replay v1 receipts once: surviving copies can date old tombstones without reviving them.
const RECEIPT: &str = r#"{"schema_version":2}"#;
const MAX_ENTRIES: usize = 16_384;
const MAX_TRANSCRIPT: u64 = 64 * 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 256 * 1024 * 1024;
const MAX_LINE: usize = 1024 * 1024;
const MAX_EVENTS: usize = 100_000;
type Session = [u8; 32];

// The product roots are documented under the common hook input fields. Ord provides a stable
// choice among observed source labels when an event was copied to more than one product root.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
enum Source {
    App,
    Ide,
    Cli,
}

const ROOTS: [(Source, &str); 3] = [
    (Source::App, "antigravity"),
    (Source::Ide, "antigravity-ide"),
    (Source::Cli, "antigravity-cli"),
];

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::App => "Antigravity App",
            Self::Ide => "Antigravity IDE",
            Self::Cli => "Antigravity CLI",
        }
    }
}

// Only these root-level fields are deserialized. Serde skips all other JSON values without
// materializing them; neither their contents nor their shape can supply usage evidence.
#[derive(Deserialize)]
struct TranscriptStep<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    status: Option<Cow<'a, str>>,
    step_index: Option<u32>,
    #[serde(rename = "created_at")]
    timestamp: Option<DateTime<Utc>>,
    model: Option<String>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct UsageBuckets {
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl UsageBuckets {
    fn total(self) -> Option<u64> {
        [
            self.input_tokens,
            self.cache_read_tokens,
            self.output_tokens,
        ]
        .into_iter()
        .try_fold(0u64, |total, bucket| {
            total.checked_add(bucket.unwrap_or_default())
        })
        .filter(|&total| total <= i32::MAX as u64)
    }

    fn has_evidence(self) -> bool {
        self.input_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.output_tokens.is_some()
    }

    fn merge(self, other: Self) -> Option<Self> {
        let merged = Self {
            input_tokens: compatible(self.input_tokens, other.input_tokens)?,
            cache_read_tokens: compatible(self.cache_read_tokens, other.cache_read_tokens)?,
            output_tokens: compatible(self.output_tokens, other.output_tokens)?,
        };
        merged.total()?;
        Some(merged)
    }
}

#[derive(Deserialize, Serialize)]
struct Observation {
    timestamp: DateTime<Utc>,
    source: Source,
    model: Option<String>,
    // true + no model is a durable veto on generation inference. An explicit
    // transcript label still wins; a later unlabelled copy cannot lift the veto.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    model_from_generation: bool,
    usage: UsageBuckets,
}

#[derive(Deserialize, Serialize)]
struct NativeEvent {
    session: Session,
    step: String,
    // A conflict retains its key (but not ambiguous usage), even if one copy later disappears.
    observation: Option<Observation>,
    // Competing timestamps can straddle midnight or a quota reset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    conflict_times: Vec<DateTime<Utc>>,
}

impl NativeEvent {
    // Both layouts shipped as schema 1. Decode the UUID directly as u128:
    // a JSON Value or an untagged enum can lose precision before hashing it.
    fn from_legacy(json: &str) -> serde_json::Result<Self> {
        #[derive(Deserialize)]
        struct LegacyEvent {
            session: u128,
            step_index: u64,
            observation: Option<Observation>,
        }

        let legacy: LegacyEvent = serde_json::from_str(json)?;
        let session = hash_session(legacy.session);
        let step = match u32::try_from(legacy.step_index) {
            Ok(index) => step_digest(&session, index),
            // A legacy-only wide index must neither disappear nor alias a live u32 step.
            Err(_) => {
                let mut key = [0; 40];
                key[..32].copy_from_slice(&session);
                key[32..].copy_from_slice(&legacy.step_index.to_be_bytes());
                sha256_hex(&key)
            }
        };
        Ok(Self {
            session,
            step,
            observation: legacy.observation,
            conflict_times: Vec::new(),
        })
    }

    fn merge(existing: &Self, incoming: &Self) -> Self {
        let observation = existing
            .observation
            .as_ref()
            .zip(incoming.observation.as_ref())
            .and_then(|(existing, incoming)| existing.merge(incoming));
        let mut conflict_times = Vec::new();
        if observation.is_none() {
            for event in [existing, incoming] {
                conflict_times.extend_from_slice(&event.conflict_times);
                if let Some(observation) = &event.observation {
                    conflict_times.push(observation.timestamp);
                }
            }
            conflict_times.sort_unstable();
            conflict_times.dedup();
        }
        Self {
            session: existing.session,
            step: existing.step.clone(),
            observation,
            conflict_times,
        }
    }
}

impl Observation {
    fn merge(&self, other: &Self) -> Option<Self> {
        if self.timestamp != other.timestamp {
            return None;
        }
        let usage = self.usage.merge(other.usage)?;
        let left = self.model.as_deref();
        let right = other.model.as_deref();
        let (model, model_from_generation) =
            match (self.model_from_generation, other.model_from_generation) {
                (true, false) if right.is_some() => (right, false),
                (false, true) if left.is_some() => (left, false),
                (true, true) => (left.filter(|_| left == right), true),
                (left_generated, right_generated) => {
                    (compatible(left, right)?, left_generated || right_generated)
                }
            };
        Some(Self {
            timestamp: self.timestamp,
            source: self.source.min(other.source),
            model: model.map(str::to_owned),
            model_from_generation,
            usage,
        })
    }

    fn into_local(self) -> Option<LocalEvent> {
        let input = self.usage.input_tokens;
        let read = self.usage.cache_read_tokens;
        let output = self.usage.output_tokens;
        Some(LocalEvent {
            timestamp: self.timestamp,
            source: self.source.label(),
            model: self
                .model
                .filter(|model| safe_model_name(model))
                .unwrap_or_default(),
            tokens: TokenBreakdown {
                // Native input is uncached, and output already includes reasoning.
                input: input.unwrap_or_default(),
                cache_read: read.unwrap_or_default(),
                output: output.unwrap_or_default(),
                ..TokenBreakdown::default()
            },
            total: self.usage.total()?,
            cache_usage: input
                .zip(read)
                .and_then(|(input, read)| input.checked_add(read).map(|prompt| (read, prompt))),
            // Native usage has no separate cache-write bucket.
            pricing_complete: input.is_some() && read.is_some() && output.is_some(),
        })
    }
}

fn compatible<T: Eq>(left: Option<T>, right: Option<T>) -> Option<Option<T>> {
    match (left, right) {
        (Some(left), Some(right)) if left != right => None,
        (left, right) => Some(left.or(right)),
    }
}

fn standard_home() -> Option<PathBuf> {
    // In particular, do not use a shell's HOME to override USERPROFILE on Windows.
    std::env::home_dir().filter(|home| home.is_absolute())
}

pub(super) fn is_available() -> bool {
    standard_home().is_some_and(|home| available_at(&home))
}

fn available_at(home: &Path) -> bool {
    let Ok(root) = LocalDirectory::open(&home.join(".gemini")) else {
        return false;
    };
    let mut available = false;
    visit_transcripts(&root, |_, _, _, _, _| {
        available = true;
        Ok(false)
    })
    .is_ok()
        && available
}

pub(super) fn scan_with_status(storage: &Storage) -> Result<Observations, LogCacheError> {
    scan_native(storage, standard_home().as_deref())
}

#[cfg(test)]
pub(super) fn scan_home(
    storage: &Storage,
    home: Option<&Path>,
) -> Result<Vec<LocalEvent>, LogCacheError> {
    scan_native(storage, home).map(|scan| scan.native)
}

#[cfg(test)]
fn scan_at(
    storage: &Storage,
    home: Option<&Path>,
) -> Result<(Vec<LocalEvent>, bool), LogCacheError> {
    scan_native(storage, home).map(|scan| (scan.native, scan.incomplete))
}

pub(super) fn scan_native(
    storage: &Storage,
    home: Option<&Path>,
) -> Result<Observations, LogCacheError> {
    let mut partial = home.is_none();
    let root =
        home.and_then(|home| optional(LocalDirectory::open(&home.join(".gemini")), &mut partial));
    if let Some(root) = &root {
        let mut receipts = HashSet::new();
        let mut remaining = MAX_SCAN_BYTES;
        let mut events = Vec::new();
        let mut remaining_events = MAX_EVENTS;
        let has_ledger = storage.has_usage_events(PROVIDER_ID, IDENTITY_KEY, LEDGER_SCHEMA)?;
        let incomplete_walk = visit_transcripts(root, |file, name, session, source, stamp| {
            let receipt = file_receipt(&file, &(source, name))?;
            if has_ledger
                && storage
                    .load_log_events(PROVIDER_ID, &receipt, stamp.size, stamp.modified_nanos)?
                    .as_deref()
                    == Some(RECEIPT)
            {
                receipts.insert(receipt);
                return Ok(true);
            }
            let Some(rest) = remaining.checked_sub(stamp.size) else {
                partial = true;
                return Ok(false);
            };
            remaining = rest;
            events.clear();
            let mut reader = BufReader::new((&file).take(stamp.size));
            let parsed = parse_jsonl(&mut reader, session, source, &mut events, remaining_events);
            if parsed.is_err()
                || reader.into_inner().limit() != 0
                || fingerprint(&file) != Some(stamp)
            {
                partial = true;
                return Ok(true);
            }
            remaining_events -= events.len();
            record_events(storage, &events)?;
            if matches!(parsed, Ok(true)) {
                partial = true;
            } else if !events.is_empty() {
                storage.save_log_events(
                    PROVIDER_ID,
                    &receipt,
                    stamp.size,
                    stamp.modified_nanos,
                    RECEIPT,
                )?;
                receipts.insert(receipt);
            }
            Ok(remaining_events > 0)
        })?;
        partial |= incomplete_walk || remaining_events == 0;
        if !partial {
            storage.prune_log_events(PROVIDER_ID, &receipts)?;
        }
    }
    let mut retained = storage.load_usage_events_rekeyed(
        PROVIDER_ID,
        IDENTITY_KEY,
        LEDGER_SCHEMA,
        NativeEvent::from_legacy,
        |event| &event.step,
        NativeEvent::merge,
    )?;
    // Only a copy of the same step can date a tombstone. Another step in
    // the same session can be weeks later and is not evidence of recovery.
    let unlocated_conflict = retained
        .iter()
        .any(|event| event.observation.is_none() && event.conflict_times.is_empty());
    let mut unverified = HashSet::new();
    let mut updates = Vec::new();
    if let Some(root) = &root {
        // Resolve only the winning complete observations, even if their transcript is gone.
        let review = generation::recover(storage, root, &retained)?;
        unverified = review.unverified;
        for (index, model) in review.updates {
            let event = &mut retained[index];
            if let Some(mut observation) = event.observation.take() {
                observation.model = model;
                observation.model_from_generation = true;
                updates.push(NativeEvent {
                    session: event.session,
                    step: std::mem::take(&mut event.step),
                    observation: Some(observation),
                    conflict_times: Vec::new(),
                });
            }
        }
        record_events(storage, &updates)?;
    }
    let mut events = Vec::with_capacity(retained.len());
    let mut conflicts = HashSet::new();
    for (index, event) in retained.into_iter().chain(updates).enumerate() {
        let Some(observation) = event.observation else {
            conflicts.extend(event.conflict_times);
            continue;
        };
        let deferred = observation.model_from_generation && unverified.contains(&index);
        if let Some(mut local) = observation.into_local() {
            // A busy source or a deferred review only affects this projection.
            local.pricing_complete &= !deferred;
            events.push(local);
        }
    }
    // As with a pi conflict, an unverified zero marks only its containing
    // day and windows. It contributes no tokens, price, cache or model row.
    events.extend(conflicts.into_iter().map(|timestamp| LocalEvent {
        timestamp,
        source: "",
        model: String::new(),
        tokens: TokenBreakdown::default(),
        total: 0,
        cache_usage: None,
        pricing_complete: false,
    }));
    Ok(Observations {
        native: events,
        incomplete: partial,
        unlocated_conflict,
        ..Default::default()
    })
}

fn record_events(storage: &Storage, events: &[NativeEvent]) -> Result<(), LogCacheError> {
    storage.record_usage_events_merged(
        PROVIDER_ID,
        IDENTITY_KEY,
        LEDGER_SCHEMA,
        events,
        |event| Ok(event.step.clone()),
        |incoming, prior| Some(NativeEvent::merge(prior, incoming)),
    )?;
    Ok(())
}

fn optional<T>(value: Result<T, SnapshotError>, partial: &mut bool) -> Option<T> {
    match value {
        Ok(value) => Some(value),
        Err(SnapshotError::Missing) => None,
        Err(_) => {
            *partial = true;
            None
        }
    }
}

fn fingerprint(file: &File) -> Option<LogFileFingerprint> {
    LogFileFingerprint::from_metadata(&file.metadata().ok()?)
}

pub(in crate::providers) fn file_receipt(
    file: &File,
    key: &impl Serialize,
) -> Result<PathBuf, LogCacheError> {
    // Distinguish same-size, same-mtime replacements. Never pass an actual path to storage.
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        file.metadata()
            .ok()
            .map(|m| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
    };
    #[cfg(windows)]
    let identity = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file and the writable output are valid for the synchronous call.
        (unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0).then_some((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    };
    #[cfg(not(any(unix, windows)))]
    let identity = ();
    Ok(PathBuf::from(usage_event_key(&(key, identity))?))
}

fn visit_transcripts(
    root: &LocalDirectory,
    mut visit: impl FnMut(
        File,
        &str,
        Session,
        Source,
        LogFileFingerprint,
    ) -> Result<bool, LogCacheError>,
) -> Result<bool, LogCacheError> {
    let mut partial = false;
    for (source, product) in ROOTS {
        let Some(brain) = optional(
            root.directory(product)
                .and_then(|dir| dir.directory("brain")),
            &mut partial,
        ) else {
            continue;
        };
        let mut next = Ok(true);
        let result = brain.visit(MAX_ENTRIES, |name, _| {
            if !matches!(next, Ok(true)) {
                return;
            }
            let Some(session) = session_digest(name) else {
                return;
            };
            let file = brain
                .directory(name)
                .and_then(|dir| dir.directory(".system_generated"))
                .and_then(|dir| dir.directory("logs"))
                .and_then(|dir| dir.file("transcript.jsonl"));
            let Some(file) = optional(file, &mut partial) else {
                return;
            };
            let Some(stamp) = fingerprint(&file) else {
                partial = true;
                return;
            };
            if stamp.size > MAX_TRANSCRIPT {
                partial = true;
                return;
            }
            if stamp.size != 0 {
                next = visit(file, name, session, source, stamp);
            }
        });
        partial |= result.is_err();
        if !next? {
            break;
        }
    }
    Ok(partial)
}

fn session_uuid(name: &str) -> Option<u128> {
    let name = name.as_bytes();
    if name.len() != 36 {
        return None;
    }
    let mut uuid = 0u128;
    for (index, &byte) in name.iter().enumerate() {
        if matches!(index, 8 | 13 | 18 | 23) {
            if byte != b'-' {
                return None;
            }
        } else {
            uuid = (uuid << 4) | u128::from((byte as char).to_digit(16)?);
        }
    }
    (uuid != 0).then_some(uuid)
}

fn session_digest(name: &str) -> Option<Session> {
    session_uuid(name).map(hash_session)
}

fn hash_session(uuid: u128) -> Session {
    Sha256::digest(uuid.to_be_bytes()).into()
}

fn step_digest(session: &Session, step: u32) -> String {
    let mut key = [0; 36];
    key[..32].copy_from_slice(session);
    key[32..].copy_from_slice(&step.to_be_bytes());
    sha256_hex(&key)
}

fn parse_jsonl(
    reader: &mut impl BufRead,
    session: Session,
    source: Source,
    events: &mut Vec<NativeEvent>,
    limit: usize,
) -> io::Result<bool> {
    let mut partial = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = reader
            .by_ref()
            .take((MAX_LINE + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        if count > MAX_LINE {
            partial = true;
            if line.last() != Some(&b'\n') {
                reader.skip_until(b'\n')?;
            }
            continue;
        }
        let line = line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        if events.len() == limit {
            return Ok(true);
        }
        if !line.starts_with(b"{") {
            partial = true;
            continue;
        }
        // Ignored JSON strings need not be UTF-8-checked by a byte deserializer.
        let Some(step) = std::str::from_utf8(line)
            .ok()
            .and_then(|line| serde_json::from_str::<TranscriptStep<'_>>(line).ok())
        else {
            partial = true;
            continue;
        };
        if step.kind != "PLANNER_RESPONSE" || step.status.as_deref() != Some("DONE") {
            continue;
        }
        let usage = UsageBuckets {
            input_tokens: step.input_tokens,
            cache_read_tokens: step.cache_read_tokens,
            output_tokens: step.output_tokens,
        };
        let (Some(index), Some(timestamp)) = (step.step_index, step.timestamp) else {
            partial = true;
            continue;
        };
        if !usage.has_evidence()
            || usage.total().is_none()
            || index > i32::MAX as u32
            || !(0..=253_402_300_799).contains(&timestamp.timestamp())
        {
            partial = true;
            continue;
        }
        events.push(NativeEvent {
            session,
            step: step_digest(&session, index),
            observation: Some(Observation {
                timestamp,
                source,
                model: step.model.filter(|model| safe_model_name(model)),
                model_from_generation: false,
                usage,
            }),
            conflict_times: Vec::new(),
        });
    }
    Ok(partial)
}

#[cfg(test)]
#[path = "native_generation_tests.rs"]
mod generation_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    pub(super) const SESSION: &str = "deadbeef-abcd-1234-abcd-000000000001";
    pub(super) const OTHER_SESSION: &str = "deadbeef-abcd-1234-abcd-000000000002";
    pub(super) const TIME: &str = "2026-06-24T23:50:00-03:00";

    pub(super) fn line(step: u64, output: u64, model: Option<&str>) -> String {
        format!(
            "{{\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"step_index\":{step},\"created_at\":\"{TIME}\",\"input_tokens\":2,\"cache_read_tokens\":11,\"output_tokens\":{output},\"model\":{}}}",
            serde_json::to_string(&model).unwrap()
        )
    }

    pub(super) fn transcript_path(home: &Path, root: &str, session: &str) -> PathBuf {
        home.join(".gemini")
            .join(root)
            .join("brain")
            .join(session)
            .join(".system_generated/logs/transcript.jsonl")
    }

    pub(super) fn write_transcript(home: &Path, root: &str, session: &str, text: &str) {
        let path = transcript_path(home, root, session);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn projects_only_root_usage_and_keeps_unknown_models_and_partial_buckets() {
        let complete = line(0, 3, Some("gemini-4-neon"));
        let text = [
            complete.clone(),
            line(1, 0, None),
            format!(r#"{{"type":"PLANNER_RESPONSE","status":"DONE","step_index":2,"created_at":"{TIME}","output_tokens":5,"message":{{"input_tokens":30,"model":"not-root"}},"thinking_tokens":100}}"#),
            complete.replace("PLANNER_RESPONSE", "USER_INPUT"),
            complete.replace("DONE", "RUNNING"),
            complete.replace("\"DONE\"", "{\"DONE\":null}"),
            complete.replace("\"input_tokens\":2", "\"input_tokens\":-2"),
            complete.replace("\"input_tokens\":2", "\"input_tokens\":2.0"),
            complete.replace("\"input_tokens\":2", "\"input_tokens\":18446744073709551615"),
            complete.replace("-03:00", ""),
            format!(r#"{{"type":"PLANNER_RESPONSE","status":"DONE","step_index":3,"created_at":"{TIME}","usage":{{"input_tokens":30}}}}"#),
            r#"{"type":"PLANNER_RESPONSE","status":"DONE","step_index":4,"#.to_owned(),
        ]
        .join("\n");
        let mut parsed = Vec::new();
        assert!(parse_jsonl(
            &mut text.as_bytes(),
            [1; 32],
            Source::App,
            &mut parsed,
            MAX_EVENTS
        )
        .unwrap());
        assert_eq!(parsed.len(), 3);
        let mut events = parsed
            .into_iter()
            .map(|event| event.observation.unwrap().into_local().unwrap());
        let first = events.next().unwrap();
        assert_eq!(first.timestamp.to_rfc3339(), "2026-06-25T02:50:00+00:00");
        assert_eq!(first.model, "gemini-4-neon");
        assert_eq!(
            (
                first.tokens.input,
                first.tokens.cache_read,
                first.tokens.output
            ),
            (2, 11, 3)
        );
        assert_eq!(
            (first.total, first.cache_usage, first.pricing_complete),
            (16, Some((11, 13)), true)
        );
        let unknown = events.next().unwrap();
        assert!(unknown.model.is_empty());
        assert_eq!(unknown.total, 13);
        assert!(unknown.pricing_complete);
        let partial = events.next().unwrap();
        assert!(partial.model.is_empty());
        assert_eq!(
            (partial.total, partial.cache_usage, partial.pricing_complete),
            (5, None, false)
        );
    }

    #[test]
    fn scans_standard_roots_and_retains_independent_steps_and_sessions_after_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let home = canonical.as_path();
        let db = home.join("ledger.sqlite");
        let storage = Storage::open(&db).unwrap();
        let observed = line(1, 3, Some("gemini-4-hydrogen"));
        write_transcript(home, "antigravity", SESSION, &line(1, 3, None));
        write_transcript(home, "antigravity-cli", OTHER_SESSION, &observed);
        write_transcript(
            home,
            "antigravity-ide",
            &SESSION.to_ascii_uppercase(),
            &format!(
                "{observed}\n{observed}\n{}",
                line(2, 3, Some("gemini-4-hydrogen"))
            ),
        );
        write_transcript(home, "antigravity", "not-a-uuid", &observed);
        write_transcript(home, "another-product", SESSION, &observed);
        fs::write(
            home.join(".gemini/antigravity/brain/transcript.jsonl"),
            &observed,
        )
        .unwrap();

        let assert_events = |events: Vec<LocalEvent>| {
            assert_eq!(events.len(), 3);
            let mut labels = events.iter().map(|event| event.source).collect::<Vec<_>>();
            labels.sort_unstable();
            assert_eq!(
                labels,
                ["Antigravity App", "Antigravity CLI", "Antigravity IDE"]
            );
            assert!(events
                .iter()
                .all(|event| event.total == 16 && event.model == "gemini-4-hydrogen"));
        };
        assert_events(scan_home(&storage, Some(home)).unwrap());
        drop(storage);
        fs::remove_dir_all(home.join(".gemini")).unwrap();
        let storage = Storage::open(&db).unwrap();
        assert_events(scan_home(&storage, Some(home)).unwrap());
    }

    #[derive(Serialize)]
    struct CostEvent {
        session: u128,
        step_index: u64,
        observation: Option<Observation>,
    }

    fn cost_event(index: u64, output: u64) -> CostEvent {
        CostEvent {
            session: session_uuid(SESSION).unwrap(),
            step_index: index,
            observation: Some(Observation {
                timestamp: TIME.parse().unwrap(),
                source: Source::Cli,
                model: Some("gemini-4-neon".into()),
                model_from_generation: false,
                usage: UsageBuckets {
                    input_tokens: Some(2),
                    cache_read_tokens: Some(11),
                    output_tokens: Some(output),
                },
            }),
        }
    }

    fn seed_cost(storage: &Storage, events: &[CostEvent]) {
        storage
            .record_usage_events(PROVIDER_ID, IDENTITY_KEY, LEDGER_SCHEMA, events, |event| {
                usage_event_key(&(event.session, event.step_index))
            })
            .unwrap();
    }

    #[test]
    fn upgrades_deleted_cost_history_without_truncating_uuid_or_wide_step() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("ledger.sqlite");
        let storage = Storage::open(&db).unwrap();
        seed_cost(&storage, &[cost_event(1, 3), cost_event((1 << 32) + 1, 4)]);
        let mut other = cost_event(1, 5);
        other.session = session_uuid(OTHER_SESSION).unwrap();
        seed_cost(&storage, &[other]);
        let assert_history = |storage: &Storage| {
            let events = scan_home(storage, None).unwrap();
            let mut totals: Vec<_> = events.iter().map(|event| event.total).collect();
            totals.sort_unstable();
            assert_eq!(totals, [16, 17, 18]);
            assert!(events.iter().all(|event| event.model == "gemini-4-neon"));
        };
        assert_history(&storage);
        let ledger: Vec<NativeEvent> = storage
            .load_usage_events(PROVIDER_ID, IDENTITY_KEY, LEDGER_SCHEMA)
            .unwrap();
        let session = session_digest(SESSION).unwrap();
        assert!(ledger
            .iter()
            .any(|event| { event.session == session && event.step == step_digest(&session, 1) }));
        let stored = serde_json::to_string(&ledger).unwrap();
        assert!(!stored.contains("step_index"));
        assert!(!stored.contains(&session_uuid(SESSION).unwrap().to_string()));
        drop(storage);
        assert_history(&Storage::open(&db).unwrap());
    }

    #[test]
    fn merges_cost_and_digest_rows_before_projection_and_preserves_conflicts_on_replay() {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        let db = home.join("ledger.sqlite");
        let storage = Storage::open(&db).unwrap();
        let lines = [line(1, 3, None), line(2, 4, None), line(3, 3, None)].join("\n");
        write_transcript(&home, "antigravity", SESSION, &lines);
        assert_eq!(scan_home(&storage, Some(&home)).unwrap().len(), 3);
        let mut partial = cost_event(1, 3);
        partial.observation.as_mut().unwrap().usage.input_tokens = None;
        let mut conflict = cost_event(3, 3);
        conflict.observation = None;
        seed_cost(
            &storage,
            &[partial, cost_event(2, 3), conflict, cost_event(4, 5)],
        );
        fs::remove_dir_all(home.join(".gemini")).unwrap();
        let assert_merged = |storage: &Storage| {
            let (events, partial) = scan_at(storage, Some(&home)).unwrap();
            assert!(!partial);
            assert_eq!(events.iter().filter(|event| event.total > 0).count(), 2);
            assert!(events.iter().any(|event| event.total == 0
                && !event.pricing_complete
                && event.timestamp == TIME.parse::<DateTime<Utc>>().unwrap()));
            let merged = events.iter().find(|event| event.total == 16).unwrap();
            assert_eq!(merged.source, "Antigravity App");
            assert_eq!(merged.model, "gemini-4-neon");
            assert!(merged.pricing_complete);
            assert!(events.iter().any(|event| event.total == 18));
            let rows: Vec<NativeEvent> = storage
                .load_usage_events(PROVIDER_ID, IDENTITY_KEY, LEDGER_SCHEMA)
                .unwrap();
            assert_eq!(rows.len(), 4);
            assert_eq!(rows.iter().filter(|e| e.observation.is_none()).count(), 2);
        };
        assert_merged(&storage);
        drop(storage);
        write_transcript(&home, "antigravity-ide", SESSION, &line(4, 5, None));
        write_transcript(&home, "antigravity-cli", SESSION, &lines);
        assert_merged(&Storage::open(&db).unwrap());
    }

    #[test]
    fn rolls_back_rekeying_if_canonical_write_fails() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("ledger.sqlite");
        let storage = Storage::open(&db).unwrap();
        seed_cost(&storage, &[cost_event(1, 3), cost_event(2, 4)]);
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_upgrade BEFORE INSERT ON local_usage_events
             BEGIN SELECT RAISE(ABORT, 'failed write'); END;",
        )
        .unwrap();
        assert!(scan_home(&storage, None).is_err());
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM local_usage_events WHERE instr(event_json, 'step_index') > 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        conn.execute_batch("DROP TRIGGER reject_upgrade").unwrap();
        assert_eq!(scan_home(&storage, None).unwrap().len(), 2);
    }

    #[test]
    fn conflicting_copies_do_not_replace_or_double_count_a_step() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let home = canonical.as_path();
        let db = home.join("ledger.sqlite");
        let storage = Storage::open(&db).unwrap();
        write_transcript(home, "antigravity", SESSION, &line(1, 3, None));
        assert_eq!(scan_home(&storage, Some(home)).unwrap().len(), 1);
        write_transcript(home, "antigravity-cli", SESSION, &line(1, 4, None));
        let check = |storage: &Storage| {
            let (events, partial) = scan_at(storage, Some(home)).unwrap();
            assert!(!partial);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].total, 0);
            assert!(!events[0].pricing_complete);
            assert!(events[0].model.is_empty() && events[0].cache_usage.is_none());
        };
        check(&storage);
        drop(storage);
        fs::remove_file(transcript_path(home, "antigravity-cli", SESSION)).unwrap();
        let storage = Storage::open(&db).unwrap();
        check(&storage);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_transcripts_and_path_components() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let home = canonical.as_path();
        let unrelated = home.join("other.jsonl");
        fs::write(&unrelated, line(1, 3, None)).unwrap();
        let linked_file = transcript_path(home, "antigravity", SESSION);
        fs::create_dir_all(linked_file.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&unrelated, linked_file).unwrap();
        let linked_directory = transcript_path(home, "antigravity-ide", OTHER_SESSION);
        let hidden = home.join("hidden");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("transcript.jsonl"), line(1, 3, None)).unwrap();
        let logs = linked_directory.parent().unwrap();
        fs::create_dir_all(logs.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(hidden, logs).unwrap();
        let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
        assert!(scan_home(&storage, Some(home)).unwrap().is_empty());
    }

    #[test]
    fn bounds_each_line_and_skips_malformed_utf8_without_parsing_a_suffix_as_a_record() {
        let good = line(3, 4, Some("gemini-4-neon"));
        let mut bytes = vec![b' '; MAX_LINE + 1];
        bytes.extend_from_slice(good.as_bytes());
        bytes.extend_from_slice(b"\n\xff\n");
        bytes.extend_from_slice(&good.as_bytes()[..good.len() - 1]);
        bytes.extend_from_slice(b",\"message\":\"\xff\"}\n");
        for bad in [
            good.replace(
                "\"input_tokens\":2",
                "\"input_tokens\":2,\"input_tokens\":4",
            ),
            good.replace("\"step_index\":3", "\"step_index\":2147483648"),
            good.replace("\"input_tokens\":2", "\"input_tokens\":2147483648"),
            good.replace("\"created_at\":", "\"created_at\":null,\"extra\":"),
        ] {
            bytes.extend_from_slice(bad.as_bytes());
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(good.as_bytes());
        let mut events = Vec::new();
        assert!(parse_jsonl(
            &mut bytes.as_slice(),
            [0; 32],
            Source::App,
            &mut events,
            MAX_EVENTS
        )
        .unwrap());
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].observation.as_ref().unwrap().usage.total(),
            Some(17)
        );
    }

    #[test]
    fn persists_only_digests_and_allowlisted_metadata_even_after_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let home = canonical.as_path();
        let db = home.join("ledger.sqlite");
        let storage = Storage::open(&db).unwrap();
        let mut lines = Vec::new();
        for (index, model) in [
            "C:\\private\\secret",
            "gemini-4-neon/secret",
            "x@example.org",
            "gemini-4-secret",
            "gemini-4-neon\nsecret",
            "model-placeholder-secret",
        ]
        .iter()
        .enumerate()
        {
            let mut row = line(index as u64, 3, Some(model));
            row.pop();
            row.push_str(
                r#","message":"secret","title":"secret","argument":{"model":"gemini-4-neon"}}"#,
            );
            lines.push(row);
        }
        write_transcript(home, "antigravity", SESSION, &lines.join("\n"));
        assert!(available_at(home));
        let events = scan_home(&storage, Some(home)).unwrap();
        assert_eq!(events.len(), lines.len());
        assert!(events
            .iter()
            .all(|event| event.model.is_empty() && event.total == 16));
        let cache = storage
            .recoverable_log_events(PROVIDER_ID, IDENTITY_KEY, PROVIDER_ID)
            .unwrap();
        let ledger = storage
            .load_usage_events::<serde_json::Value>(PROVIDER_ID, IDENTITY_KEY, LEDGER_SCHEMA)
            .unwrap();
        assert_eq!(cache.len(), 1);
        assert_eq!(ledger.len(), lines.len());
        let persisted = format!("{cache:?}{ledger:?}");
        for sensitive in [
            "secret",
            "example.org",
            "gemini-4-neon",
            "transcript.jsonl",
            "step_index",
            SESSION,
            &session_uuid(SESSION).unwrap().to_string(),
        ] {
            assert!(!persisted.contains(sensitive));
        }
        drop(storage);
        fs::remove_dir_all(home.join(".gemini")).unwrap();
        let storage = Storage::open(&db).unwrap();
        let restored = scan_home(&storage, None).unwrap();
        assert_eq!(restored.len(), lines.len());
        assert!(restored.iter().all(|event| event.model.is_empty()));
    }

    #[test]
    fn oversized_and_hardlinked_files_cannot_enable_or_supply_usage() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let home = canonical.as_path();
        let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
        write_transcript(home, "antigravity", SESSION, &line(1, 3, None));
        let file = transcript_path(home, "antigravity", SESSION);
        fs::hard_link(&file, home.join("outside")).unwrap();
        assert!(!available_at(home));
        let (events, partial) = scan_at(&storage, Some(home)).unwrap();
        assert!(events.is_empty() && partial);
        fs::remove_file(home.join("outside")).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(MAX_TRANSCRIPT + 1)
            .unwrap();
        assert!(!available_at(home));
        let (events, partial) = scan_at(&storage, Some(home)).unwrap();
        assert!(events.is_empty() && partial);
        fs::write(&file, line(1, 3, None)).unwrap();
        assert!(available_at(home));
        let (events, partial) = scan_at(&storage, Some(home)).unwrap();
        assert_eq!(events.len(), 1);
        assert!(!partial);
    }

    #[test]
    fn truncated_history_is_global_but_conflicts_retain_only_their_own_dates() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(temp.path()).unwrap();
        let home = canonical.as_path();
        let storage = Storage::open(&home.join("ledger.sqlite")).unwrap();
        let valid = line(1, 3, Some("gemini-4-neon"));
        write_transcript(home, "antigravity", SESSION, &format!("{valid}\n{{"));
        let (events, partial) = scan_at(&storage, Some(home)).unwrap();
        assert!(partial);
        assert_eq!(events[0].total, 16);
        write_transcript(home, "antigravity", SESSION, &valid);
        let other_time = "2026-07-03T02:50:00Z";
        write_transcript(
            home,
            "antigravity-ide",
            SESSION,
            &line(1, 4, None).replace(TIME, other_time),
        );
        write_transcript(home, "antigravity-cli", OTHER_SESSION, &line(1, 1, None));
        let check = || {
            let (events, partial) = scan_at(&storage, Some(home)).unwrap();
            assert!(!partial);
            assert_eq!(events.iter().map(|event| event.total).sum::<u64>(), 14);
            let mut gaps: Vec<_> = events
                .iter()
                .filter(|event| event.total == 0 && !event.pricing_complete)
                .map(|event| event.timestamp)
                .collect();
            gaps.sort_unstable();
            assert_eq!(
                gaps,
                [TIME, other_time].map(|t| t.parse::<DateTime<Utc>>().unwrap())
            );
        };
        check();
        fs::remove_dir_all(home.join(".gemini")).unwrap();
        check();
    }

    #[test]
    fn replay_dates_a_legacy_tombstone_without_reinstating_the_surviving_copy() {
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        let db = home.join("ledger.sqlite");
        let storage = Storage::open(&db).unwrap();
        let mut lost = cost_event(1, 3);
        lost.observation = None;
        let mut later = cost_event(2, 5);
        let later_at = "2026-07-10T12:00:00Z".parse().unwrap();
        later.observation.as_mut().unwrap().timestamp = later_at;
        seed_cost(&storage, &[lost, later]);
        let (events, partial) = scan_at(&storage, Some(&home)).unwrap();
        assert!(!partial);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].timestamp, later_at);
        assert!(events[0].pricing_complete && events[0].total == 18);

        write_transcript(&home, "antigravity", SESSION, &line(1, 3, None));
        let file = File::open(transcript_path(&home, "antigravity", SESSION)).unwrap();
        let receipt = file_receipt(&file, &(Source::App, SESSION)).unwrap();
        let stamp = fingerprint(&file).unwrap();
        storage
            .save_log_events(
                PROVIDER_ID,
                &receipt,
                stamp.size,
                stamp.modified_nanos,
                r#"{"schema_version":1}"#,
            )
            .unwrap();
        drop(file);
        let check = |storage: &Storage| {
            let (events, partial) = scan_at(storage, Some(&home)).unwrap();
            assert!(!partial);
            assert_eq!(events.len(), 2);
            assert!(events.iter().any(|e| e.total == 18 && e.pricing_complete));
            assert!(events.iter().any(|e| e.total == 0
                && !e.pricing_complete
                && e.timestamp == TIME.parse::<DateTime<Utc>>().unwrap()));
        };
        check(&storage);
        drop(storage);
        fs::remove_dir_all(home.join(".gemini")).unwrap();
        check(&Storage::open(&db).unwrap());
    }

    #[test]
    fn orphan_tombstone_cannot_restore_a_revoked_week_or_taint_new_usage_after_reopen() {
        use super::super::{local_usage::update_usage, mapper::parse_statusline};
        let temp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(temp.path()).unwrap();
        let db = home.join("ledger.sqlite");
        let storage = Storage::open(&db).unwrap();
        let pricing = crate::pricing::test_bundled_pricing();
        let report = |session: &str, week: &str| {
            let payload = serde_json::json!({
                "plan_tier":"Pro",
                "quota":{
                    "gemini-5h":{"remaining_fraction":0.86,"reset_time":session},
                    "gemini-weekly":{"remaining_fraction":0.59,"reset_time":week},
                    "3p-5h":{"remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00Z"}
                }
            });
            parse_statusline(&serde_json::to_vec(&payload).unwrap())
                .unwrap()
                .1
        };
        let prior = "2026-12-07T10:00:00Z".parse().unwrap();
        let now = "2026-12-09T10:00:00Z";
        let old = report("2026-12-07T11:00:00Z", "2026-12-07T12:00:00Z");
        let mut revoked = cost_event(1, 3);
        let mut observation = revoked.observation.take().unwrap();
        observation.timestamp = prior;
        let original = update_usage(
            &storage,
            Observations {
                native: vec![observation.into_local().unwrap()],
                ..Default::default()
            },
            prior,
            &pricing,
            &old.windows,
            old.shared_argon,
        )
        .unwrap();
        assert_eq!(original.weekly_cycle.unwrap().tokens, 16);
        seed_cost(&storage, &[revoked]);
        let offline = |storage: &Storage| {
            let scan = scan_native(storage, Some(&home)).unwrap();
            assert!(scan.unlocated_conflict && !scan.incomplete);
            let usage = update_usage(
                storage,
                scan,
                now.parse().unwrap(),
                &pricing,
                &[],
                Default::default(),
            )
            .unwrap();
            assert!(usage.weekly_cycles.is_empty());
            assert!(usage.last_30_days.is_none());
        };
        offline(&storage);
        drop(storage);
        offline(&Storage::open(&db).unwrap());

        write_transcript(
            &home,
            "antigravity",
            SESSION,
            &line(2, 5, Some("gemini-4-neon")).replace(TIME, now),
        );
        for _ in 0..2 {
            let storage = Storage::open(&db).unwrap();
            let live = report("2026-12-09T11:00:00Z", "2026-12-14T12:00:00Z");
            let usage = update_usage(
                &storage,
                scan_native(&storage, Some(&home)).unwrap(),
                now.parse().unwrap(),
                &pricing,
                &live.windows,
                live.shared_argon,
            )
            .unwrap();
            assert_eq!(usage.weekly_cycles.len(), 1);
            let month = usage.last_30_days.unwrap();
            assert_eq!(month.tokens, 18);
            assert!(!month.estimate_complete);
            for period in [usage.today, usage.session_cycle, usage.weekly_cycle] {
                let period = period.unwrap();
                assert_eq!(period.tokens, 18);
                assert!(period.estimate_complete);
            }
        }

        // A later import proves some usage in the old week, but not the
        // whole archived subtotal. A second replay must not upgrade it.
        write_transcript(
            &home,
            "antigravity-ide",
            OTHER_SESSION,
            &line(3, 1, Some("gemini-4-neon")).replace(TIME, "2026-12-07T09:00:00Z"),
        );
        for _ in 0..2 {
            let storage = Storage::open(&db).unwrap();
            let usage = update_usage(
                &storage,
                scan_native(&storage, Some(&home)).unwrap(),
                now.parse().unwrap(),
                &pricing,
                &[],
                Default::default(),
            )
            .unwrap();
            let recovered = &usage.weekly_cycles[0].usage;
            assert_eq!(recovered.tokens, 14);
            assert!(!recovered.estimate_complete);
            assert!(recovered.estimated_cost_usd.is_some());
            assert!(recovered.estimated_limit_usd.is_none());
            let month = usage.last_30_days.unwrap();
            assert_eq!(month.tokens, 32);
            assert!(month.estimated_cost_usd.is_some());
            assert!(!month.estimate_complete);
            assert!(usage.today.unwrap().estimate_complete);
            assert!(usage.daily.iter().all(|day| day.estimate_complete));
        }
        let storage = Storage::open(&db).unwrap();
        let later = update_usage(
            &storage,
            scan_native(&storage, Some(&home)).unwrap(),
            "2027-01-06T10:00:00Z".parse().unwrap(),
            &pricing,
            &[],
            Default::default(),
        )
        .unwrap();
        let month = later.last_30_days.unwrap();
        assert_eq!(month.tokens, 18);
        assert!(month.estimate_complete);
    }
}
