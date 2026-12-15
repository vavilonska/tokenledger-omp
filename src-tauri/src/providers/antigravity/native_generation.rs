use std::{
    cell::Cell,
    collections::{hash_map::Entry, HashMap, HashSet},
    fs::File,
    time::SystemTime,
};

use chrono::{DateTime, Utc};
use rusqlite::{blob::Blob, Connection, MAIN_DB};
use serde::{Deserialize, Serialize};

use super::{
    safe_model_name, session_digest, sqlite, step_digest, usage_event_key, LocalDirectory,
    LogCacheError, NativeEvent, Session, SnapshotError, Storage, MAX_ENTRIES, ROOTS,
};

const MAX_DATABASE: u64 = 256 * 1024 * 1024;
const MAX_DATABASES: usize = 128;
const MAX_SCAN_BYTES: u64 = 512 * 1024 * 1024;
const ROTATION_LEDGER: &str = "antigravity-generation-rotation";
const MAX_ROWS: usize = 50_000;
const MAX_BLOB: usize = 8 * 1024 * 1024;
const MAX_VARINTS: usize = 500_000;

struct Target {
    event: usize,
    timestamp: DateTime<Utc>,
    usage: [u64; 3], // Uncached input, cache read, output (including reasoning).
}

enum Candidate {
    Matched(String),
    Inconclusive,
    Conflict,
}

#[derive(Default)]
struct Work<'a> {
    targets: HashMap<&'a str, Target>,
    files: Vec<(usize, String)>,
    needs_model: bool,
}

// Round-robin by session, never by filesystem enumeration order. Rotate the two
// queues independently so unresolved sessions and rechecks both make progress.
// Only session digests survive a restart, never filenames or database contents.
#[derive(Default, Deserialize, Serialize)]
struct Rotation {
    next: [Session; 2],
    recheck_first: bool,
}

struct Budget {
    files: usize,
    bytes: u64,
    interrupted: bool,
}

#[derive(Default)]
pub(super) struct Review {
    // None is a proven conflict, not a missing, busy, invalid or skipped source.
    pub(super) updates: HashMap<usize, Option<String>>,
    pub(super) unverified: HashSet<usize>,
}

pub(super) fn recover(
    storage: &Storage,
    root: &LocalDirectory,
    events: &[NativeEvent],
) -> Result<Review, LogCacheError> {
    let mut review = Review::default();
    let mut sessions = HashMap::<Session, Work>::new();
    for (event, entry) in events.iter().enumerate() {
        let Some(observation) = &entry.observation else {
            continue;
        };
        // A named transcript is authoritative. A revoked generation stays
        // unattributed even if all but one of the competing records vanish.
        if observation.model.is_some() != observation.model_from_generation {
            continue;
        }
        let usage = observation.usage;
        let (Some(input), Some(cache_read), Some(output)) = (
            usage.input_tokens,
            usage.cache_read_tokens,
            usage.output_tokens,
        ) else {
            continue;
        };
        let work = sessions.entry(entry.session).or_default();
        work.needs_model |= observation.model.is_none();
        work.targets.insert(
            &entry.step,
            Target {
                event,
                timestamp: observation.timestamp,
                usage: [input, cache_read, output],
            },
        );
    }
    if sessions.is_empty() {
        return Ok(review);
    }

    // Discover every matching copy before spending the database budget. Keep
    // the three parent handles pinned while the per-session queues are drained.
    let mut directories = Vec::new();
    let mut incomplete_walk = false;
    for (_, product) in ROOTS {
        let dir = match root
            .directory(product)
            .and_then(|dir| dir.directory("conversations"))
        {
            Ok(dir) => dir,
            Err(SnapshotError::Missing) => continue,
            Err(_) => {
                incomplete_walk = true;
                continue;
            }
        };
        let directory = directories.len();
        let result = dir.visit(MAX_ENTRIES, |name, _| {
            let Some(session) = name.strip_suffix(".db").and_then(session_digest) else {
                return;
            };
            if let Some(work) = sessions.get_mut(&session) {
                work.files.push((directory, name.to_owned()));
            }
        });
        incomplete_walk |= result.is_err();
        directories.push(dir);
    }

    let rotation = storage
        .load_usage_events::<Rotation>(ROTATION_LEDGER, "", 1)?
        .pop()
        .unwrap_or_default();
    let mut queues = [Vec::new(), Vec::new()];
    for (session, work) in &sessions {
        if work.files.is_empty() {
            if incomplete_walk {
                review.defer(work);
            }
            continue;
        }
        queues[usize::from(!work.needs_model)].push((*session, work));
    }
    for (queue, next) in queues.iter_mut().zip(rotation.next) {
        // Pop in ascending order starting at the first deferred digest, wrapping once.
        queue.sort_unstable_by_key(|(session, _)| std::cmp::Reverse((*session < next, *session)));
    }
    let mut budget = Budget {
        files: MAX_DATABASES,
        bytes: MAX_SCAN_BYTES,
        interrupted: false,
    };
    let mut turn = usize::from(rotation.recheck_first);
    let mut found = HashMap::new();
    loop {
        if queues[turn].is_empty() {
            turn = 1 - turn;
        }
        let Some(&(session, work)) = queues[turn].last() else {
            break;
        };
        let fresh = budget.files == MAX_DATABASES;
        let mut complete = !incomplete_walk;
        found.clear();
        for (directory, name) in &work.files {
            if budget.files == 0 {
                budget.interrupted = true;
                complete = false;
                break;
            }
            budget.files -= 1;
            let Some(models) = conversation_models(
                &directories[*directory],
                name,
                &session,
                &work.targets,
                &mut budget,
            ) else {
                complete = false;
                if budget.interrupted {
                    break;
                }
                continue;
            };
            for (event, model) in models {
                add_candidate(&mut found, event, || model);
            }
        }
        if !complete && (!budget.interrupted || fresh) {
            review.defer(work);
        }
        for (event, candidate) in found.drain() {
            review.apply(event, candidate, events, complete);
        }
        // If a session straddles the budget boundary, try it first next time.
        // A session too large for even a fresh pass must not strand its peers.
        if budget.interrupted && !fresh {
            break;
        }
        queues[turn].pop();
        turn = 1 - turn;
        if budget.interrupted {
            break;
        }
    }
    if queues.iter().any(|queue| !queue.is_empty()) {
        for (_, work) in queues.iter().flatten() {
            review.defer(work);
        }
        let next = Rotation {
            next: queues.map(|queue| queue.last().map_or([0; 32], |(session, _)| *session)),
            recheck_first: turn == 1,
        };
        storage.record_usage_events(ROTATION_LEDGER, "", 1, &[next], |_| {
            usage_event_key(&ROTATION_LEDGER)
        })?;
    }
    Ok(review)
}

impl Review {
    fn defer(&mut self, work: &Work<'_>) {
        self.unverified
            .extend(work.targets.values().map(|target| target.event));
    }

    fn apply(
        &mut self,
        event: usize,
        candidate: Candidate,
        events: &[NativeEvent],
        complete: bool,
    ) {
        let Some(observation) = &events[event].observation else {
            return;
        };
        let model = match candidate {
            Candidate::Conflict => None,
            Candidate::Matched(model) => {
                if let Some(previous) = &observation.model {
                    if previous == &model {
                        return;
                    }
                    // The old source can disappear before its competing copy is seen.
                    None
                } else if !complete {
                    return;
                } else {
                    Some(model)
                }
            }
            Candidate::Inconclusive => {
                self.unverified.insert(event);
                return;
            }
        };
        self.updates.insert(event, model);
    }
}

fn add_candidate(
    found: &mut HashMap<usize, Candidate>,
    event: usize,
    candidate: impl FnOnce() -> Candidate,
) {
    match found.entry(event) {
        Entry::Vacant(slot) => {
            slot.insert(candidate());
        }
        Entry::Occupied(mut slot) => {
            slot.insert(Candidate::Conflict); // Never disambiguate competing rows by label or tokens.
        }
    }
}

/// Do not create SQLite sidecars, replay journals or read a moving producer snapshot. If the
/// producer is writing, a later ordinary refresh can recover the model from a settled copy.
fn settled_stamp(dir: &LocalDirectory, name: &str, file: &File) -> Option<(u64, SystemTime)> {
    let metadata = file.metadata().ok()?;
    if !(512..=MAX_DATABASE).contains(&metadata.len()) {
        return None;
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        if !matches!(
            dir.file(&format!("{name}{suffix}")),
            Err(SnapshotError::Missing)
        ) {
            return None;
        }
    }
    Some((metadata.len(), metadata.modified().ok()?))
}

fn conversation_models(
    dir: &LocalDirectory,
    name: &str,
    session: &Session,
    targets: &HashMap<&str, Target>,
    budget: &mut Budget,
) -> Option<HashMap<usize, Candidate>> {
    let file = dir.file(name).ok()?;
    let before = settled_stamp(dir, name, &file)?;
    let Some(bytes) = budget.bytes.checked_sub(before.0) else {
        budget.interrupted = true;
        return None;
    };
    budget.bytes = bytes;
    let conn = sqlite::open(&file, before.0)?;
    plain_tables(&conn)?;
    let owner = conn
        .query_one(
            "SELECT CASE WHEN typeof(cascade_id)='text' AND octet_length(cascade_id)=36
            THEN cascade_id END FROM main.trajectory_meta NOT INDEXED",
            [],
            |row| Ok(row.get_ref(0)?.as_str().ok().and_then(session_digest)),
        )
        .ok()??;
    if &owner != session {
        return None;
    }
    let models = project(&conn, session, targets)?;
    drop(conn);
    (settled_stamp(dir, name, &file)? == before).then_some(models)
}

// No views, virtual tables, computed columns or user-supplied rowid aliases:
// a projection must refer to real stored fields of the very same blob row.
fn plain_tables(conn: &Connection) -> Option<()> {
    let count: i64 = conn
        .query_one(
            "SELECT count(*) FROM main.sqlite_schema WHERE type='table' AND rootpage>0
            AND name IN ('trajectory_meta','steps','gen_metadata')",
            [],
            |row| row.get(0),
        )
        .ok()?;
    if count != 3 {
        return None;
    }
    for sql in [
        "PRAGMA main.table_xinfo(trajectory_meta)",
        "PRAGMA main.table_xinfo(steps)",
        "PRAGMA main.table_xinfo(gen_metadata)",
    ] {
        let mut columns = conn.prepare(sql).ok()?;
        let mut rows = columns.query([]).ok()?;
        while let Some(row) = rows.next().ok()? {
            if row.get::<_, i64>(6).ok()? != 0
                || row
                    .get_ref(1)
                    .ok()?
                    .as_str()
                    .ok()?
                    .eq_ignore_ascii_case("rowid")
            {
                return None;
            }
        }
    }
    Some(())
}

fn project(
    conn: &Connection,
    session: &Session,
    targets: &HashMap<&str, Target>,
) -> Option<HashMap<usize, Candidate>> {
    let mut verified = HashMap::new();
    let mut seen = HashSet::new();
    let budget = Cell::new(MAX_VARINTS);
    // Only digests of step IDs are retained; compare those while scanning the
    // narrow index projection, not by persisting reversible conversation IDs.
    let mut step = conn
        .prepare(
            "SELECT rowid, CASE WHEN typeof(idx)='integer' THEN idx END,
           CASE WHEN typeof(step_type)='integer' THEN step_type END,
           CASE WHEN typeof(status)='integer' THEN status END, typeof(metadata)='blob'
         FROM main.steps NOT INDEXED",
        )
        .ok()?;
    let mut rows = step.query([]).ok()?;
    let mut remaining = MAX_ROWS;
    while let Some(row) = rows.next().ok()? {
        remaining = remaining.checked_sub(1)?;
        let index: u32 = row.get(1).ok()?;
        if index > i32::MAX as u32 {
            return None;
        }
        let Some(target) = targets.get(step_digest(session, index).as_str()) else {
            continue;
        };
        if !seen.insert(index) {
            return None;
        }
        let (rowid, kind, status): (i64, i64, i64) =
            (row.get(0).ok()?, row.get(2).ok()?, row.get(3).ok()?);
        if (kind, status) != (15, 3) {
            continue; // PLANNER_RESPONSE, DONE.
        }
        if !row.get::<_, bool>(4).ok()? {
            return None;
        }
        let blob = conn
            .blob_open(MAIN_DB, c"steps", c"metadata", rowid, true)
            .ok()?;
        if matches_timestamp(Message::new(&blob, &budget)?, target.timestamp)? {
            verified.insert(u64::from(index), target);
        }
    }
    let mut found = HashMap::new();
    if verified.is_empty() {
        return Some(found);
    }
    let mut gen = conn
        .prepare("SELECT rowid, typeof(data)='blob' FROM main.gen_metadata NOT INDEXED")
        .ok()?;
    let mut rows = gen.query([]).ok()?;
    let mut matches = HashSet::new();
    while let Some(row) = rows.next().ok()? {
        remaining = remaining.checked_sub(1)?;
        if !row.get::<_, bool>(1).ok()? {
            return None;
        }
        let blob = conn
            .blob_open(MAIN_DB, c"gen_metadata", c"data", row.get(0).ok()?, true)
            .ok()?;
        let mut metadata = Message::new(&blob, &budget)?;
        let mut chat = None;
        let mut single_chat = true;
        matches.clear();
        while let Some((tag, value)) = metadata.next()? {
            match (tag, value) {
                // CortexStepGeneratorMetadata.chat_model is a message, but it also contains
                // prompts and responses. Keep only its byte range until a step has matched.
                (1, Wire::Bytes(message)) if chat.is_none() => chat = Some(message),
                (1, _) => single_chat = false,
                // CortexStepGeneratorMetadata.step_indices is a packed repeated int32;
                // protobuf also accepts the ordinary unpacked encoding.
                (2, Wire::Bytes(mut packed)) => {
                    while !packed.is_empty() {
                        let index = packed.varint()?;
                        if index > i32::MAX as u64 {
                            return None;
                        }
                        if verified.contains_key(&index) {
                            matches.insert(index);
                        }
                    }
                }
                (2, Wire::Varint(index)) => {
                    if index > i32::MAX as u64 {
                        return None;
                    }
                    if verified.contains_key(&index) {
                        matches.insert(index);
                    }
                }
                (2, _) => return None,
                _ => {}
            }
        }
        if matches.is_empty() {
            continue;
        }
        let evidence = if single_chat {
            chat.and_then(model_usage)
        } else {
            None
        };
        for index in matches.drain() {
            let target = verified[&index];
            add_candidate(&mut found, target.event, || {
                evidence
                    .as_ref()
                    .filter(|(_, usage)| *usage == target.usage)
                    .and_then(|(model, _)| model.model_id())
                    .map_or(Candidate::Inconclusive, Candidate::Matched)
            });
        }
    }
    Some(found)
}

fn matches_timestamp(mut metadata: Message<'_, '_>, timestamp: DateTime<Utc>) -> Option<bool> {
    // CortexStepMetadata.created_at is a google.protobuf.Timestamp. Native exports
    // can round it to whole seconds, so compare at their available precision.
    let (mut seconds, mut nanos) = (None, None);
    let mut created_at = false;
    while let Some((tag, wire)) = metadata.next()? {
        if tag != 1 {
            continue;
        }
        let Wire::Bytes(mut created) = wire else {
            return None;
        };
        if created_at {
            return None;
        }
        created_at = true;
        while let Some((tag, wire)) = created.next()? {
            match (tag, wire) {
                (1, Wire::Varint(value)) if seconds.is_none() => seconds = Some(value as i64),
                (2, Wire::Varint(value)) if nanos.is_none() && value < 1_000_000_000 => {
                    nanos = Some(value as u32);
                }
                (1 | 2, _) => return None,
                _ => {}
            }
        }
    }
    if !created_at {
        return None;
    }
    let observed_nanos = timestamp.timestamp_subsec_nanos();
    Some(
        seconds.unwrap_or(0) == timestamp.timestamp()
            && (observed_nanos == 0 || observed_nanos == nanos.unwrap_or(0)),
    )
}

fn model_usage<'blob, 'conn>(
    mut chat: Message<'blob, 'conn>,
) -> Option<(Message<'blob, 'conn>, [u64; 3])> {
    let (mut model, mut tokens) = (None, None);
    while let Some((tag, wire)) = chat.next()? {
        match (tag, wire) {
            (4, Wire::Bytes(usage)) if tokens.is_none() => tokens = Some(token_counts(usage)?),
            (19, Wire::Bytes(name)) if model.is_none() => model = Some(name),
            (4 | 19, _) => return None,
            _ => {} // Skip other ChatModelMetadata fields, including prompts, bodies and reasoning.
        }
    }
    Some((model?, tokens?))
}

fn token_counts(mut usage: Message<'_, '_>) -> Option<[u64; 3]> {
    let mut cache_write = false;
    let mut counts = [None; 3];
    while let Some((tag, wire)) = usage.next()? {
        let slot = match tag {
            2 => 0, // input_tokens
            5 => 1, // cache_read_tokens
            3 => 2, // output_tokens
            4 => {
                // A positive cache write is not accounted for by the native transcript.
                if cache_write || !matches!(wire, Wire::Varint(0)) {
                    return None;
                }
                cache_write = true;
                continue;
            }
            _ => continue,
        };
        let Wire::Varint(count) = wire else {
            return None;
        };
        if counts[slot].replace(count).is_some() || count > i64::MAX as u64 {
            return None;
        }
    }
    // Protobuf omits zero-valued counters; only compare against complete transcript buckets.
    Some(counts.map(|count| count.unwrap_or_default()))
}

/// Minimal protobuf wire reader over an incremental SQLite BLOB handle. It never fetches an
/// unknown field's length-delimited payload (nor any whole blob) into Rust-owned memory.
struct Message<'blob, 'conn> {
    blob: &'blob Blob<'conn>,
    budget: &'blob Cell<usize>,
    cursor: usize,
    end: usize,
}

enum Wire<'blob, 'conn> {
    Varint(u64),
    Bytes(Message<'blob, 'conn>),
    Fixed,
}

impl<'blob, 'conn> Message<'blob, 'conn> {
    fn new(blob: &'blob Blob<'conn>, budget: &'blob Cell<usize>) -> Option<Self> {
        if blob.len() > MAX_BLOB {
            return None;
        }
        Some(Self {
            blob,
            budget,
            cursor: 0,
            end: blob.len(),
        })
    }

    fn is_empty(&self) -> bool {
        self.cursor == self.end
    }

    fn advance(&mut self, len: usize) -> Option<usize> {
        let start = self.cursor;
        self.cursor = start.checked_add(len).filter(|&pos| pos <= self.end)?;
        Some(start)
    }

    fn varint(&mut self) -> Option<u64> {
        self.budget.set(self.budget.get().checked_sub(1)?);
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let mut byte = [0];
            let start = self.advance(1)?;
            self.blob.read_at_exact(&mut byte, start).ok()?;
            let byte = byte[0];
            if shift == 63 && byte > 1 {
                return None;
            }
            value |= u64::from(byte & 127) << shift;
            if byte < 128 {
                if shift != 0 && byte == 0 {
                    return None;
                }
                return Some(value);
            }
        }
        None
    }

    fn next(&mut self) -> Option<Option<(u64, Wire<'blob, 'conn>)>> {
        if self.is_empty() {
            return Some(None);
        }
        let key = self.varint()?;
        let tag = key >> 3;
        if !(1..(1 << 29)).contains(&tag) {
            return None;
        }
        let wire = match key & 7 {
            0 => Wire::Varint(self.varint()?),
            1 | 5 => {
                self.advance(if key & 7 == 1 { 8 } else { 4 })?;
                Wire::Fixed
            }
            2 => {
                let size = usize::try_from(self.varint()?).ok()?;
                let cursor = self.advance(size)?;
                Wire::Bytes(Self {
                    blob: self.blob,
                    budget: self.budget,
                    cursor,
                    end: self.cursor,
                })
            }
            _ => return None,
        };
        Some(Some((tag, wire)))
    }

    fn model_id(&self) -> Option<String> {
        let length = self.end - self.cursor;
        let mut buffer = [0; 96];
        let bytes = buffer.get_mut(..length)?;
        self.blob.read_at_exact(bytes, self.cursor).ok()?;
        let model = std::str::from_utf8(bytes).ok()?;
        safe_model_name(model).then(|| model.to_owned())
    }
}
