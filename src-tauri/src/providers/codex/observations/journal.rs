use super::*;
use crate::storage::StorageError;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    coverage::initialize(db)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS quota_observations (
           identity_key TEXT NOT NULL, pool TEXT NOT NULL DEFAULT 'main' CHECK(pool='main'),
           reset_ms INTEGER NOT NULL, period_seconds INTEGER NOT NULL DEFAULT 604800 CHECK(period_seconds=604800),
           source TEXT NOT NULL, event_ms INTEGER NOT NULL, received_ms INTEGER NOT NULL,
           used_percent REAL NOT NULL CHECK(used_percent BETWEEN 0 AND 100),
           precision_ms INTEGER NOT NULL, quality TEXT NOT NULL, epoch INTEGER NOT NULL,
           PRIMARY KEY(identity_key, reset_ms, source, event_ms, used_percent)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS quota_time ON quota_observations(identity_key,reset_ms,event_ms);
         CREATE INDEX IF NOT EXISTS quota_source_time ON quota_observations(identity_key,source,event_ms);
         CREATE INDEX IF NOT EXISTS quota_generation_time ON quota_observations(identity_key,event_ms,reset_ms);
         CREATE INDEX IF NOT EXISTS quota_exhausted ON quota_observations(identity_key,reset_ms,event_ms) WHERE used_percent=100;
         CREATE TABLE IF NOT EXISTS quota_legacy_cutoff(
            identity_key TEXT NOT NULL,reset_ms INTEGER NOT NULL,cutoff_ms INTEGER NOT NULL,
            PRIMARY KEY(identity_key,reset_ms)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS quota_coverage (
           identity_key TEXT NOT NULL, source TEXT NOT NULL, through_ms INTEGER,
           checked_ms INTEGER NOT NULL, complete INTEGER NOT NULL, epoch INTEGER NOT NULL,
           PRIMARY KEY(identity_key,source)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS quota_windows (
           identity_key TEXT NOT NULL, reset_ms INTEGER NOT NULL, source TEXT NOT NULL,
           first_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL, first_used REAL NOT NULL,
           last_used REAL NOT NULL, exhausted_ms INTEGER,
           PRIMARY KEY(identity_key,reset_ms,source)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS quota_steps (
           identity_key TEXT NOT NULL, reset_ms INTEGER NOT NULL, a INTEGER NOT NULL, b INTEGER NOT NULL,
           high REAL NOT NULL, shadow_pp REAL NOT NULL, issue TEXT,
           PRIMARY KEY(identity_key,reset_ms,b)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS quota_revisions ON quota_steps(identity_key,reset_ms,issue,b)
           WHERE issue IS NOT NULL OR shadow_pp>0;
         CREATE TABLE IF NOT EXISTS quota_rollout_blocks (
           identity_key TEXT NOT NULL, day_ms INTEGER NOT NULL, digest BLOB NOT NULL,
           PRIMARY KEY(identity_key,day_ms)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS quota_inputs (
           identity_key TEXT NOT NULL, block_ms INTEGER NOT NULL, digest BLOB NOT NULL, end_ms INTEGER NOT NULL,
           PRIMARY KEY(identity_key,block_ms)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS quota_vetoes (
           identity_key TEXT NOT NULL, source TEXT NOT NULL, first_ms INTEGER NOT NULL, last_ms INTEGER NOT NULL,
           PRIMARY KEY(identity_key,last_ms,first_ms,source)
         ) WITHOUT ROWID;
         CREATE VIEW IF NOT EXISTS quota_plateaus AS
         WITH samples AS (
           SELECT q.*, lag(event_ms) OVER (PARTITION BY identity_key,reset_ms,source ORDER BY event_ms,used_percent) AS prior_ms,
             EXISTS(SELECT 1 FROM quota_observations p WHERE p.identity_key=q.identity_key AND p.event_ms=q.event_ms
               AND (p.reset_ms<>q.reset_ms OR abs(p.used_percent-q.used_percent)>1e-9
                  OR (p.used_percent<>q.used_percent AND (p.used_percent IN (0,100) OR q.used_percent IN (0,100))))) AS conflict
           FROM quota_observations q
         ), breaks AS (
           SELECT *, CASE WHEN abs(lag(used_percent) OVER w-used_percent)<=1e-9 AND lag(epoch) OVER w=epoch
             AND (lag(used_percent) OVER w=used_percent OR
                  (lag(used_percent) OVER w NOT IN (0,100) AND used_percent NOT IN (0,100)))
             AND NOT conflict AND NOT lag(conflict) OVER w AND event_ms-prior_ms <=
             CASE WHEN source='omp_history' THEN 3900000 ELSE 330000 END
             AND NOT EXISTS(SELECT 1 FROM quota_observations other WHERE other.identity_key=s.identity_key
               AND other.event_ms>s.prior_ms AND other.event_ms<s.event_ms
               AND (other.reset_ms<>s.reset_ms OR abs(other.used_percent-s.used_percent)>1e-9
                  OR (other.used_percent<>s.used_percent AND (other.used_percent IN (0,100) OR s.used_percent IN (0,100)))))
             THEN 0 ELSE 1 END AS split
           FROM samples s WINDOW w AS (PARTITION BY identity_key,reset_ms,source ORDER BY event_ms,used_percent)
         ), numbered AS (
           SELECT *, sum(split) OVER (PARTITION BY identity_key,reset_ms,source ORDER BY event_ms,used_percent) AS segment FROM breaks
         ) SELECT identity_key,reset_ms,source,used_percent,min(event_ms) AS first_seen,max(event_ms) AS last_seen,
           count(*) AS sample_count, max(conflict) AS conflict FROM numbered GROUP BY identity_key,reset_ms,source,segment;",
    )?;
    history::initialize(db)
}

type Dirty = BTreeMap<i64, i64>;
fn mark(dirty: &mut Dirty, reset: i64, at: i64) {
    dirty
        .entry(reset)
        .and_modify(|t| *t = (*t).min(at))
        .or_insert(at);
}

// The file cache may replay an entire archive after a restart. Skip unchanged
// days before attempting per-point SQL; hash the actual times, not the bucket.
fn changed_rollouts(db: &Connection, id: &str, points: &[Point]) -> rusqlite::Result<Vec<Point>> {
    let mut changed = Vec::new();
    let mut receipt = db.prepare(
        "INSERT INTO quota_rollout_blocks VALUES(?1,?2,?3)
         ON CONFLICT(identity_key,day_ms) DO UPDATE SET digest=excluded.digest
         WHERE digest<>excluded.digest",
    )?;
    for block in points.chunk_by(|a, b| a.at_ms / 86_400_000 == b.at_ms / 86_400_000) {
        let mut hash = Sha256::new();
        for p in block {
            hash.update(p.at_ms.to_le_bytes());
            hash.update(p.reset_ms.to_le_bytes());
            hash.update(p.percent.to_le_bytes());
        }
        if receipt.execute(params![
            id,
            block[0].at_ms / 86_400_000 * 86_400_000,
            hash.finalize().as_slice()
        ])? != 0
        {
            changed.extend_from_slice(block);
        }
    }
    Ok(changed)
}

// Only a successful full scan advances the local clock. Received times of
// replayed points never advance a source's event cursor or establish freshness.
fn ingest(
    db: &Connection,
    id: &str,
    source: &str,
    now: i64,
    points: &[Point],
    complete: bool,
    dirty: &mut Dirty,
) -> rusqlite::Result<()> {
    let epoch: i64 = db.query_row(
        "INSERT INTO quota_coverage VALUES(?1,?2,?3,?4,?5,0)
         ON CONFLICT(identity_key,source) DO UPDATE SET
          epoch=epoch+(NOT excluded.complete OR NOT complete),
          through_ms=CASE WHEN excluded.complete THEN excluded.checked_ms ELSE through_ms END,
          checked_ms=excluded.checked_ms,complete=excluded.complete RETURNING epoch",
        params![id, source, complete.then_some(now), now, complete],
        |row| row.get(0),
    )?;
    if points.is_empty() {
        return Ok(());
    }
    let mut insert = db.prepare(
        "INSERT INTO quota_observations(identity_key,reset_ms,source,event_ms,received_ms,used_percent,precision_ms,quality,epoch)
         VALUES(?1,?2,?3,?4,?5,?6,1,?7,?8) ON CONFLICT DO NOTHING")?;
    let mut index = db.prepare(
        "INSERT INTO quota_windows VALUES(?1,?2,?3,?4,?4,?5,?5,?6)
         ON CONFLICT(identity_key,reset_ms,source) DO UPDATE SET
           first_ms=min(first_ms,excluded.first_ms),last_ms=max(last_ms,excluded.last_ms),
           first_used=CASE WHEN excluded.first_ms<first_ms THEN excluded.first_used ELSE first_used END,
           last_used=CASE WHEN excluded.last_ms>last_ms THEN excluded.last_used ELSE last_used END,
           exhausted_ms=coalesce(min(exhausted_ms,excluded.exhausted_ms),exhausted_ms,excluded.exhausted_ms)")?;
    let quality = if source == "wham" {
        "live-receipt"
    } else {
        "attributed-log"
    };
    for &p in points {
        if !p.valid(now)
            || insert.execute(params![
                id, p.reset_ms, source, p.at_ms, now, p.percent, quality, epoch
            ])? == 0
        {
            continue;
        }
        index.execute(params![
            id,
            p.reset_ms,
            source,
            p.at_ms,
            p.percent,
            (p.percent == 100.0).then_some(p.at_ms)
        ])?;
        mark(dirty, p.reset_ms, p.at_ms);
    }
    Ok(())
}

// This is an input-change index, not a quota time grid. Compare the same
// deduplicated event stream used for pricing, including late and removed facts.
fn changes(
    db: &Connection,
    id: &str,
    ranges: &mut [(i64, i64)],
    since: i64,
) -> rusqlite::Result<Vec<(i64, i64)>> {
    const BLOCK: i64 = 3_600_000;
    ranges.sort_unstable();
    let mut previous = db
        .prepare("SELECT block_ms,digest,end_ms FROM quota_inputs WHERE identity_key=?1 AND block_ms>=?2")?
        .query_map(params![id,since.div_euclid(BLOCK)*BLOCK], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                (r.get::<_, Vec<u8>>(1)?, r.get::<_, i64>(2)?),
            ))
        })?
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let mut changed = Vec::new();
    for chunk in ranges.chunk_by(|a, b| a.0.div_euclid(BLOCK) == b.0.div_euclid(BLOCK)) {
        let start = chunk[0].0.div_euclid(BLOCK) * BLOCK;
        let mut hash = Sha256::new();
        let mut end = start;
        for &(a, b) in chunk {
            hash.update(a.to_le_bytes());
            hash.update(b.to_le_bytes());
            end = end.max(b);
        }
        let digest = hash.finalize();
        let old = previous.remove(&start);
        if old
            .as_ref()
            .is_some_and(|(bytes, _)| bytes.as_slice() == digest.as_slice())
        {
            continue;
        }
        changed.push((start, end.max(old.map_or(start, |(_, e)| e))));
        db.execute(
            "INSERT OR REPLACE INTO quota_inputs VALUES(?1,?2,?3,?4)",
            params![id, start, digest.as_slice(), end],
        )?;
    }
    for (start, (_, end)) in previous {
        changed.push((start, end));
        db.execute(
            "DELETE FROM quota_inputs WHERE identity_key=?1 AND block_ms=?2",
            params![id, start],
        )?;
    }
    Ok(changed)
}

// A contradictory copy can have the exact same activity timestamps as
// the accepted original. Journal the change in proof independently of the
// activity digest; only the intersecting guards need their steps replayed.
fn vetoes(
    db: &Connection,
    id: &str,
    scan: &Scan<'_>,
    floor: i64,
    changed: &mut Vec<(i64, i64)>,
) -> rusqlite::Result<Activity> {
    for (source, log) in [
        ("codex_jsonl", scan.codex),
        ("omp_history", scan.omp),
        ("pi", scan.pi),
    ] {
        if log.conflicts.is_empty() {
            continue;
        }
        let mut save = db.prepare(
            "INSERT INTO quota_vetoes(identity_key,source,first_ms,last_ms)
            VALUES(?1,?2,?3,?4) ON CONFLICT DO NOTHING",
        )?;
        for &(a, b) in &log.conflicts {
            if a > 0 && a <= b && b <= scan.now && save.execute(params![id, source, a, b])? != 0 {
                changed.push((a, b));
            }
        }
    }
    let spans=db.prepare("SELECT first_ms,last_ms FROM quota_vetoes WHERE identity_key=?1 AND last_ms>=?2 ORDER BY first_ms")?
        .query_map(params![id,floor-GUARD], |r|Ok((r.get(0)?,r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Activity::new(spans))
}

fn replay(
    db: &Connection,
    id: &str,
    window: &Window,
    from: i64,
    gate: &Gate,
) -> rusqlite::Result<()> {
    let reset = window.reset;
    // Resume with the high-water state immediately before the dirty suffix.
    let seed = db.query_row("SELECT b,high FROM quota_steps WHERE identity_key=?1 AND reset_ms=?2 AND b<?3 ORDER BY b DESC LIMIT 1",
        params![id, reset, from], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,f64>(1)?))).optional()?;
    let resets_json =
        serde_json::to_string(&window.resets).unwrap_or_else(|_| format!("[{reset}]"));
    let mut stmt = db.prepare(
        "SELECT event_ms,used_percent,source FROM quota_observations
         WHERE identity_key=?1 AND reset_ms IN (SELECT value FROM json_each(?2)) AND event_ms BETWEEN ?3 AND ?4
         ORDER BY event_ms",
    )?;
    let mut rows = stmt.query(params![
        id,
        resets_json,
        seed.map_or(0, |s| s.0),
        window.last
    ])?;
    let mut points: Vec<Reading> = Vec::new();
    while let Some(row) = rows.next()? {
        let at = row.get(0)?;
        let value: f64 = row.get(1)?;
        let sources = match row.get_ref(2)?.as_str().unwrap_or_default() {
            "wham" => 1,
            "omp_history" => 2,
            _ => 4,
        };
        if let Some(last) = points.last_mut().filter(|r| r.at == at) {
            last.conflict |= (last.value - value).abs() > PERCENT_WOBBLE_PP;
            if sources == 1 {
                last.value = value;
            }
            last.sources |= sources;
        } else {
            points.push(Reading {
                at,
                value,
                sources,
                conflict: false,
            });
        }
    }
    db.execute(
        "DELETE FROM quota_steps WHERE identity_key=?1 AND reset_ms=?2 AND b>=?3",
        params![id, reset, from],
    )?;
    let mut save = db.prepare("INSERT INTO quota_steps VALUES(?1,?2,?3,?4,?5,?6,?7)")?;
    let mut servers = points
        .iter()
        .enumerate()
        .filter(|(_, p)| p.sources & 1 != 0);
    let Some((mut start, first)) = servers.next() else {
        return Ok(());
    };
    let mut high = seed.map_or(first.value, |s| s.1);
    for (end, last) in servers {
        let result = gate.evaluate(&points[start..=end], high, window.exhausted);
        high = result.high;
        if last.at >= from {
            save.execute(params![
                id,
                reset,
                points[start].at,
                last.at,
                high,
                result.candidate,
                result.issue
            ])?;
        }
        start = end;
    }
    Ok(())
}

struct Window {
    reset: i64,
    resets: Vec<i64>,
    first: i64,
    last: i64,
    any_first: i64,
    any_last: i64,
    initial: f64,
    used: f64,
    exhausted: Option<i64>,
    server: bool,
    confirmed: bool,
    conflicted: bool,
}

fn resets_json(window: &Window) -> String {
    serde_json::to_string(&window.resets).unwrap_or_else(|_| format!("[{}]", window.reset))
}

// A returned generation is normally a contradiction. Only discount one unchanged
// server receipt, bracketed by the new server generation and independently seen
// at zero before the echo. Never admit the echo as a billing endpoint.
fn stale_echo(
    db: &Connection,
    id: &str,
    prev: &Window,
    next: &Window,
    prior: f64,
) -> rusqlite::Result<Option<i64>> {
    let start = next.reset - WEEK;
    let at = prev.last;
    if !prev.server
        || !next.server
        || next.initial != 0.
        || prior <= 0.
        || !equal_percent(prev.used, prior)
        || at <= next.first
        || at > start + GUARD
        || next.last <= at
    {
        return Ok(None);
    }
    db.query_row(
        "SELECT reset_ms FROM quota_observations
         WHERE identity_key=?1 AND source='wham' AND event_ms=?2
           AND reset_ms IN (SELECT value FROM json_each(?3))
           AND (SELECT count(*) FROM quota_observations
                WHERE identity_key=?1 AND reset_ms IN (SELECT value FROM json_each(?3))
                  AND event_ms>=?4)=1
           AND EXISTS(SELECT 1 FROM quota_observations
                WHERE identity_key=?1 AND event_ms>=?4 AND event_ms<?2
                  AND abs(reset_ms-?5)<=?6 AND source IN ('codex_jsonl','omp_history') AND used_percent=0)
           AND EXISTS(SELECT 1 FROM quota_observations
                WHERE identity_key=?1 AND event_ms>?2 AND event_ms<=?7
                  AND abs(reset_ms-?5)<=?6 AND source='wham')",
        params![id, at, resets_json(prev), start, next.reset, RESET_JITTER_MS, at + POLL_GAP],
        |r| r.get(0),
    )
    .optional()
}

// The deadline can move before either feed starts reporting the new week.
// Only an unchanged tail strictly before the first successor receipt is lag.
// A local receipt may disprove that order even before the first server poll.
fn delayed_tail(
    db: &Connection,
    id: &str,
    prev_resets: &str,
    next: &Window,
    prior: (i64, f64),
    timeline: &mut Timeline,
) -> rusqlite::Result<bool> {
    // The primary feeds have already established a delayed switch. Check
    // the proposed exemption against all receipts, including rounded copies.
    let first: i64 = db.query_row(
        "SELECT min(first_ms) FROM quota_windows
         WHERE identity_key=?1 AND reset_ms IN (SELECT value FROM json_each(?2))",
        params![id, resets_json(next)],
        |r| r.get(0),
    )?;
    let mut stmt = db.prepare(
        "SELECT reset_ms,event_ms,used_percent FROM quota_observations
         WHERE identity_key=?1 AND reset_ms IN (SELECT value FROM json_each(?2))
           AND event_ms>=?3 ORDER BY event_ms",
    )?;
    // Include the gap from the last server endpoint to the boundary: a
    // local rise and subsequent fall must not disappear with the old steps.
    let mut rows = stmt.query(params![id, prev_resets, prior.0])?;
    let mut previous = prior;
    let mut tail = Vec::new();
    while let Some(row) = rows.next()? {
        let at = row.get(1)?;
        let percent = row.get(2)?;
        if at >= first || progress_conflict(previous, at, percent) {
            return Ok(false);
        }
        previous = (at, percent);
        if at >= next.reset - WEEK {
            if !equal_percent(percent, prior.1) {
                return Ok(false);
            }
            tail.push((row.get::<_, i64>(0)?, at));
        }
    }
    timeline.echoes.extend(tail);
    Ok(true)
}

fn windows(
    db: &Connection,
    id: &str,
    floor: i64,
    saved: &BTreeSet<i64>,
    timeline: &mut Timeline,
) -> rusqlite::Result<Vec<Window>> {
    // A log can establish a historical boundary or earlier exhaustion, never
    // replace the server endpoints used for attribution. Cluster small reset
    // deadline jitter (e.g. 1s-5s from whole-second server/OMP rounding) into
    // one logical cycle rather than treating it as a rival conflicting week.
    let mut stmt = db.prepare(
        "SELECT w.reset_ms,w.first_ms,w.last_ms,w.first_used,w.last_used,min(o.exhausted_ms),w.source='wham',
         min(CASE WHEN o.source<>'codex_jsonl' THEN o.first_ms END),
         max(CASE WHEN o.source<>'codex_jsonl' THEN o.last_ms END)
         FROM quota_windows w JOIN quota_windows o USING(identity_key,reset_ms)
         WHERE w.identity_key=?1 AND (w.source='wham' OR (w.source='omp_history' AND NOT EXISTS(
         SELECT 1 FROM quota_windows s WHERE s.identity_key=w.identity_key AND s.reset_ms=w.reset_ms AND s.source='wham')))
         GROUP BY w.reset_ms ORDER BY w.first_ms,w.reset_ms")?;
    let rows = stmt.query_map([id], |r| {
        let reset: i64 = r.get(0)?;
        let first: i64 = r.get(1)?;
        let last: i64 = r.get(2)?;
        let any_first = r.get::<_, Option<i64>>(7)?.unwrap_or(first);
        let any_last = r.get::<_, Option<i64>>(8)?.unwrap_or(last);
        Ok(Window {
            reset,
            resets: vec![reset],
            first,
            last,
            any_first,
            any_last,
            initial: r.get(3)?,
            used: r.get(4)?,
            exhausted: r.get(5)?,
            server: r.get(6)?,
            confirmed: any_first < any_last,
            conflicted: false,
        })
    })?;
    let raw = rows.collect::<Result<Vec<_>, _>>()?;
    let mut windows: Vec<Window> = Vec::with_capacity(raw.len());
    for w in raw {
        if let Some(cluster) = windows.iter_mut().rev().find(|c| {
            c.reset.abs_diff(w.reset) <= RESET_JITTER_MS as u64
                && !(w.first > c.last
                    && ((c.used >= 100.0 && w.initial < 100.0)
                        || (w.initial == 0.0 && c.used >= 5.0)))
        }) {
            if !cluster.resets.contains(&w.reset) {
                cluster.resets.push(w.reset);
                cluster.resets.sort_unstable();
            }
            if w.server && !cluster.server {
                cluster.reset = w.reset;
                cluster.server = true;
                cluster.first = w.first;
                cluster.last = w.last;
                cluster.initial = w.initial;
                cluster.used = w.used;
            } else if w.server == cluster.server {
                if w.first < cluster.first {
                    cluster.first = w.first;
                    cluster.initial = w.initial;
                }
                if w.last > cluster.last || (w.last == cluster.last && w.used > cluster.used) {
                    cluster.last = w.last;
                    cluster.used = w.used;
                }
            }
            cluster.any_first = cluster.any_first.min(w.any_first);
            cluster.any_last = cluster.any_last.max(w.any_last);
            cluster.confirmed = cluster.any_first < cluster.any_last;
            cluster.exhausted = cluster.exhausted.into_iter().chain(w.exhausted).min();
        } else {
            windows.push(w);
        }
    }
    // A first wham may round an already materialized OMP deadline differently.
    // Keep the saved split for both billing and attribution, before checking
    // either side of it. Never substitute the OMP percentage for wham.
    for w in &mut windows {
        if w.resets.len() > 1 && !saved.contains(&w.reset) {
            if let Some(&reset) = w.resets.iter().find(|r| saved.contains(r)) {
                w.reset = reset;
            }
        }
    }
    // A native-only key cannot start or confirm a generation. It can still
    // corroborate or contradict one, including either side of a delayed switch.
    let mut native = db.prepare(
        "SELECT n.reset_ms FROM quota_windows n
         WHERE n.identity_key=?1 AND n.source='codex_jsonl'
           AND NOT EXISTS (SELECT 1 FROM quota_windows s
               WHERE s.identity_key=n.identity_key AND s.reset_ms=n.reset_ms
                 AND s.source IN ('wham','omp_history'))",
    )?;
    let mut native_rows = native.query([id])?;
    while let Some(row) = native_rows.next()? {
        let reset = row.get(0)?;
        if let Some(w) = windows
            .iter_mut()
            .filter(|w| w.reset.abs_diff(reset) <= RESET_JITTER_MS as u64)
            .min_by_key(|w| w.reset.abs_diff(reset))
        {
            w.resets.push(reset);
        }
    }
    windows.sort_by_key(|w| (w.first, w.reset));
    // While idle the deadline advances with each request. Two sources a few
    // seconds apart can cluster without ever observing a fixed deadline.
    // Compare each receipt to its OWN start, not to the cluster representative.
    let mut anchored = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM quota_observations
         WHERE identity_key=?1 AND reset_ms BETWEEN ?2 AND ?3
           AND (used_percent>0 OR abs(event_ms+604800000-reset_ms)>2000))",
    )?;
    for (index, w) in windows.iter().enumerate() {
        if w.initial == 0.
            && w.used == 0.
            && (index > 0 && w.reset - WEEK < windows[index - 1].reset
                || windows
                    .get(index + 1)
                    .is_some_and(|n| n.reset - WEEK < w.reset))
            && !anchored.query_row(
                params![id, w.reset - RESET_JITTER_MS, w.reset + RESET_JITTER_MS],
                |r| r.get::<_, bool>(0),
            )?
        {
            timeline.idle_resets.extend(&w.resets);
        }
    }
    windows.retain(|w| !timeline.idle_resets.contains(&w.reset));
    // A late significantly lower reading can disprove an old 100% timestamp.
    // The raw observation remains, but only the final uncontested plateau can cap C.
    let mut trusted = db.prepare(
        "SELECT min(p.event_ms) FROM quota_observations p
         WHERE p.identity_key=?1 AND p.reset_ms IN (SELECT value FROM json_each(?2)) AND p.used_percent=100
         AND NOT EXISTS(SELECT 1 FROM quota_observations q
           WHERE q.identity_key=p.identity_key AND q.reset_ms IN (SELECT value FROM json_each(?2))
             AND q.event_ms>=p.event_ms AND q.used_percent<100)",
    )?;
    let mut major_drop = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM quota_observations q
         WHERE q.identity_key=?1 AND q.reset_ms IN (SELECT value FROM json_each(?2))
           AND q.event_ms>=?3 AND q.used_percent<?4)",
    )?;
    for w in windows.iter_mut().filter(|w| w.reset - WEEK >= floor) {
        let json = resets_json(w);
        if let Some(raw) = w.exhausted {
            w.exhausted = trusted.query_row(params![id, json], |r| r.get(0))?;
            if w.exhausted != Some(raw) {
                let severe: bool = major_drop
                    .query_row(params![id, json, raw, 100.0 - PERCENT_WOBBLE_PP], |r| {
                        r.get(0)
                    })?;
                w.conflicted |= severe;
            }
        }
    }
    // Resolve by event order, not by deadline order. In A -> B -> A the
    // returning A cannot extend an earlier cycle or erase a confirmed B.
    let mut prior = db.prepare(
        "SELECT event_ms,used_percent FROM quota_observations
         WHERE identity_key=?1 AND reset_ms IN (SELECT value FROM json_each(?2))
           AND source=?3 AND event_ms<?4 ORDER BY event_ms DESC LIMIT 1",
    )?;
    let mut accepted: Vec<Window> = Vec::new();
    for mut w in windows {
        let start = w.reset - WEEK;
        if let Some(prev) = accepted.last_mut().filter(|p| start < p.reset) {
            let prev_resets = resets_json(prev);
            let before = prior
                .query_row(
                    params![
                        id,
                        prev_resets,
                        if prev.server { "wham" } else { "omp_history" },
                        start.min(w.first)
                    ],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)),
                )
                .optional()?;
            let confirmed = w.confirmed
                && before.is_some_and(|(_, p)| {
                    w.initial == 0.0 || (w.initial < p && !equal_percent(w.initial, p))
                });
            if !confirmed {
                // An auxiliary boundary may be too weak to create a new
                // cycle and still be strong enough to disprove continuity.
                prev.conflicted = true;
                if w.server && !prev.server && prev.last >= start {
                    accepted.pop();
                    w.conflicted = true;
                } else {
                    continue;
                }
            } else if prev.any_last >= start.min(w.any_first) {
                // A resumed CLI may log a cached limit before its first new
                // response. Only wham/OMP can initiate a cutover dispute;
                // native overlaps and historical receipts are checked below.
                let (at, percent) = before.expect("confirmed predecessor");
                if prev.last >= w.first {
                    if let Some(reset) = stale_echo(db, id, prev, &w, percent)? {
                        timeline.echoes.insert((reset, prev.last));
                    } else {
                        prev.conflicted = true;
                        w.conflicted = true;
                    }
                } else if !delayed_tail(db, id, &prev_resets, &w, (at, percent), timeline)? {
                    prev.conflicted = true;
                    w.conflicted = true;
                }
                // The old week may already have been replayed through these
                // polls. Neither its subtotal nor its steps may use that tail.
                if at < prev.last && prev.reset - WEEK >= floor {
                    db.execute(
                        "DELETE FROM quota_steps WHERE identity_key=?1 AND reset_ms=?2 AND b>?3",
                        params![id, prev.reset, at],
                    )?;
                }
                prev.last = at;
                prev.used = percent;
                prev.exhausted = prev.exhausted.filter(|t| *t < start);
            }
        }
        accepted.push(w);
    }
    // Resolve boundaries before testing overlaps: neither the withdrawn tail
    // of the previous week nor its one verified echo belongs to the new week.
    accepted.retain(|w| w.reset - WEEK >= floor);
    let mut overlap = db.prepare(
        "SELECT reset_ms,event_ms FROM quota_observations
         WHERE identity_key=?1 AND event_ms BETWEEN ?2 AND ?3
           AND reset_ms>?2 AND reset_ms<=?3+604800000 AND abs(reset_ms-?4)>?5
           AND reset_ms NOT IN (SELECT value FROM json_each(?6))",
    )?;
    for w in &mut accepted {
        let mut rows = overlap.query(params![
            id,
            w.first,
            w.last,
            w.reset,
            RESET_JITTER_MS,
            resets_json(w)
        ])?;
        while let Some(row) = rows.next()? {
            if !timeline.ignored(row.get(0)?, row.get(1)?) {
                w.conflicted = true;
                break;
            }
        }
    }
    Ok(accepted)
}

// Use one continuous suffix, never a sum of convenient jumps. Every step
// after `after` has passed the normal attribution checks, including guards.
fn interval_start(
    db: &Connection,
    id: &str,
    w: &Window,
    after: i64,
    gate: &Gate,
) -> rusqlite::Result<Option<Point>> {
    let cutoff = w.exhausted.unwrap_or(w.last);
    if w.used - w.initial < 5.0 || after >= cutoff {
        return Ok(None);
    }
    // A request spanning the first receipt cannot be assigned to either side.
    // Move the whole baseline forward to the next settled server reading.
    let mut stmt = db.prepare(
        "SELECT event_ms,used_percent FROM quota_observations
         WHERE identity_key=?1 AND reset_ms IN (SELECT value FROM json_each(?2)) AND source='wham'
           AND event_ms>=?3 AND event_ms<?4 ORDER BY event_ms",
    )?;
    let json = resets_json(w);
    let mut rows = stmt.query(params![id, json, after, cutoff])?;
    while let Some(row) = rows.next()? {
        let at_ms = row.get(0)?;
        let percent: f64 = row.get(1)?;
        if w.used - percent < 5.0 {
            break;
        }
        if !gate.activity.crosses(at_ms)
            && !gate.gaps.overlaps(at_ms, w.last)
            && !gate.conflicts.overlaps(at_ms, cutoff)
        {
            return Ok(Some(Point {
                at_ms,
                reset_ms: w.reset,
                percent,
            }));
        }
    }
    Ok(None)
}

// When strict continuous coverage cannot prove exclusive local attribution
// (e.g. sleep gaps, stale open turns, exhaustion, or uncalibrated bumps),
// fall back to a clearly labelled local-records estimate whenever we have
// real server readings and either an early-cycle baseline (<= 5%), exhaustion,
// or a closed week without major quota contradictions.
fn local_records_reference(
    db: &Connection,
    id: &str,
    w: &Window,
    cutoff: i64,
) -> rusqlite::Result<Option<Assessment>> {
    let mut stmt = db.prepare(
        "SELECT event_ms,used_percent,source FROM quota_observations
         WHERE identity_key=?1 AND reset_ms IN (SELECT value FROM json_each(?2))
           AND event_ms BETWEEN ?3 AND ?4
         ORDER BY event_ms",
    )?;
    let json = resets_json(w);
    let mut rows = stmt.query(params![id, json, w.reset - WEEK, cutoff])?;
    let mut first_percent: Option<f64> = None;
    let mut previous: Option<(i64, f64)> = None;
    let mut has_server = false;
    while let Some(row) = rows.next()? {
        let at: i64 = row.get(0)?;
        let percent: f64 = row.get(1)?;
        let source = row.get_ref(2)?.as_str().unwrap_or_default();
        if source == "wham" {
            has_server = true;
        }
        if first_percent.is_none() {
            first_percent = Some(percent);
        }
        if previous.is_some_and(|p| progress_conflict(p, at, percent)) {
            return Ok(None);
        }
        previous = Some((at, percent));
    }
    let Some(start_pct) = first_percent else {
        return Ok(None);
    };
    if !has_server || (start_pct > 5.0 && w.exhausted.is_none() && w.reset > cutoff) {
        return Ok(None);
    }
    Ok(Some(Assessment {
        cutoff,
        external: None,
        reason: None,
        interval_start: None,
        reference: true,
    }))
}

fn assess(
    db: &Connection,
    id: &str,
    w: &Window,
    scan: &Scan<'_>,
    gate: &Gate,
    is_current: bool,
) -> rusqlite::Result<Assessment> {
    let (total, issue, last_bad): (f64, Option<String>, Option<i64>) = db.query_row(
        "SELECT coalesce(sum(shadow_pp),0),coalesce(min(nullif(issue,'incompleteCoverage')),min(issue)),max(b)
         FROM quota_steps WHERE identity_key=?1 AND reset_ms=?2 AND (issue IS NOT NULL OR shadow_pp>0)",
        params![id, w.reset],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let cutoff = w.exhausted.map_or(w.last, |t| t.min(w.last));
    let covered = gate.through.is_some_and(|t| t >= w.last) && !gate.activity.crosses(cutoff);
    // pi is not in the weekly cost basis. Never span its activity, but do
    // not discard a later, independently measured Codex/OMP interval.
    let last_pi = scan
        .pi
        .activity
        .iter()
        .filter(|&&(a, b)| a <= w.last && b >= w.reset - WEEK)
        .map(|&(_, b)| b)
        .max();
    let mut interval = None;
    let reason = if w.conflicted || issue.as_deref() == Some("conflict") {
        Some("conflict")
    } else if !w.server {
        Some("incompleteCoverage")
    } else if w.exhausted.is_some() && w.used < 100.0 {
        Some("exhaustionBoundary")
    } else if w.initial != 0.0 && covered {
        let after = last_bad.max(last_pi).unwrap_or(w.first).max(w.first);
        interval = interval_start(db, id, w, after, gate)?;
        interval.is_none().then_some("coldStart")
    } else if let Some(issue) = issue.as_ref() {
        Some(match issue.as_str() {
            "mixed" => "mixed",
            "pending" => "pending",
            "exhaustionBoundary" => "exhaustionBoundary",
            "incompleteCoverage" => "incompleteCoverage",
            _ => "conflict",
        })
    } else if !covered
        || last_pi.is_some()
        || gate.gaps.overlaps(w.reset - WEEK, w.last)
        // A damaged span on a plateau is still not proof of local silence.
        || gate.conflicts.overlaps(w.reset - WEEK, cutoff)
    {
        Some("incompleteCoverage")
    } else if SHADOW && total > 0.0 {
        Some("shadow")
    } else {
        None
    };
    if matches!(
        reason,
        Some(
            "incompleteCoverage"
                | "coldStart"
                | "mixed"
                | "pending"
                | "shadow"
                | "exhaustionBoundary"
        )
    ) && w.server
        && (is_current || w.reset <= scan.now)
        && w.used >= 5.0
        && (w.exhausted.is_none() || equal_percent(w.used, 100.0))
    {
        if let Some(reference) = local_records_reference(db, id, w, cutoff)? {
            return Ok(reference);
        }
    }
    Ok(Assessment {
        cutoff,
        external: (reason.is_none() && interval.is_none()).then_some(total),
        interval_start: interval,
        reference: false,
        reason,
    })
}

#[cfg(test)]
pub(in crate::providers::codex) fn observe(
    db: &Connection,
    id: &str,
    scan: Scan<'_>,
) -> Result<Timeline, StorageError> {
    observe_with_resets(db, id, scan, None, &BTreeSet::new())
}

pub(in crate::providers::codex) fn observe_from(
    db: &Connection,
    id: &str,
    scan: Scan<'_>,
    from: Option<DateTime<Utc>>,
) -> Result<Timeline, StorageError> {
    use super::super::local_usage::cycle_storage_key;
    let mut stmt = db.prepare(
        "SELECT cycle_key FROM reset_cycle_usage
         WHERE provider_id='codex' AND identity_key=?1 AND window_id IN (?2,?3)",
    )?;
    let saved = stmt
        .query_map(
            params![id, cycle_storage_key(false), cycle_storage_key(true)],
            |r| Ok(r.get::<_, i64>(0)? + WEEK),
        )?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    observe_with_resets(db, id, scan, from, &saved)
}

fn observe_with_resets(
    db: &Connection,
    id: &str,
    scan: Scan<'_>,
    from: Option<DateTime<Utc>>,
    saved: &BTreeSet<i64>,
) -> Result<Timeline, StorageError> {
    let mut timeline = Timeline::default();
    if id.is_empty() {
        return Ok(timeline);
    }
    let gaps = coverage::track(db, id, &scan)?;
    let mut dirty = Dirty::new();
    let fresh =
        scan.live.len() == 1 && scan.live[0].at_ms == scan.now && scan.live[0].valid(scan.now);
    ingest(db, id, "wham", scan.now, scan.live, fresh, &mut dirty)?;
    let mut ranges = Vec::with_capacity(
        scan.codex.activity.len() + scan.omp.activity.len() + scan.pi.activity.len(),
    );
    for (source, evidence) in [
        ("codex_jsonl", scan.codex),
        ("omp_history", scan.omp),
        ("pi", scan.pi),
    ] {
        let complete = coverage::complete(evidence, scan.now);
        let native;
        let points = if source == "codex_jsonl" && evidence.points.iter().all(|p| p.valid(scan.now))
        {
            native = changed_rollouts(db, id, &evidence.points)?;
            &native
        } else {
            &evidence.points
        };
        ingest(db, id, source, scan.now, points, complete, &mut dirty)?;
        ranges.extend(evidence.activity.iter().map(|&(a, b)| {
            if coverage::is_stale_open(evidence, a, b, scan.now) {
                (a, a)
            } else {
                (a, b)
            }
        }));
    }
    // Failure does not erase previously certified time. The retained
    // watermark bounds that prefix; gaps can still revoke any part of it.
    let through = db.query_row("SELECT CASE WHEN count(through_ms)=4 THEN min(through_ms) END FROM quota_coverage WHERE identity_key=?1",[id],|r|r.get::<_,Option<i64>>(0))?;
    let floor = from.map_or(0, |t| t.timestamp_millis());
    let all = windows(db, id, floor, saved, &mut timeline)?;
    // The metering ledger can cover years. Only wham generations can have
    // derived intervals, so pre-baseline activity never enters this index.
    let since = all
        .iter()
        .filter(|w| w.server)
        .map(|w| w.first - GUARD)
        .min()
        .unwrap_or(scan.now - GUARD);
    ranges.retain(|&(_, end)| end >= since);
    let mut changes = changes(db, id, &mut ranges, since)?;
    let gate = Gate {
        conflicts: vetoes(db, id, &scan, floor, &mut changes)?,
        activity: Activity::new(ranges),
        through,
        gaps,
    };
    for w in &all {
        for &alias in &w.resets {
            if alias != w.reset {
                if let Some(&at) = dirty.get(&alias) {
                    mark(&mut dirty, w.reset, at);
                }
            }
        }
        if let Some(anchor) = anchor(w.reset, w.used, w.exhausted) {
            timeline.anchors.push(anchor);
        }
        if w.server {
            if let Some(at) = gate.gaps.changed_from.filter(|&at| at - GUARD <= w.last) {
                mark(&mut dirty, w.reset, at - GUARD);
            }
            for &(a, b) in &changes {
                if a - GUARD <= w.last && b.saturating_add(GUARD) >= w.first {
                    mark(&mut dirty, w.reset, a - GUARD);
                }
            }
            if let Some(t) = through {
                let mature: Option<i64> = db.query_row("SELECT min(b) FROM quota_steps WHERE identity_key=?1 AND reset_ms=?2 AND issue='pending' AND b<=?3",params![id,w.reset,t-GUARD],|r|r.get(0))?;
                if let Some(b) = mature {
                    mark(&mut dirty, w.reset, b);
                }
            }
            // A tentative successor may have paused this generation. Restore
            // its complete prefix when the new boundary becomes provable.
            if !w.conflicted && w.first < w.last && !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM quota_steps WHERE identity_key=?1 AND reset_ms=?2)",
                params![id,w.reset],|r|r.get::<_,bool>(0))? {
                mark(&mut dirty,w.reset,w.first);
            }
            if w.conflicted {
                db.execute(
                    "DELETE FROM quota_steps WHERE identity_key=?1 AND reset_ms=?2",
                    params![id, w.reset],
                )?;
            } else if let Some(&at) = dirty.get(&w.reset) {
                replay(db, id, w, at, &gate)?;
            }
            if fresh
                && w.resets.contains(&scan.live[0].reset_ms)
                && w.last == scan.now
                && all.last().is_some_and(|latest| latest.reset == w.reset)
            {
                timeline.current_reset = Some(w.reset);
            }
        }
        timeline.estimates.insert(
            w.reset,
            assess(
                db,
                id,
                w,
                &scan,
                &gate,
                timeline.current_reset == Some(w.reset),
            )?,
        );
    }
    Ok(timeline)
}
