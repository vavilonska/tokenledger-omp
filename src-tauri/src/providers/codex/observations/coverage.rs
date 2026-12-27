//! Coverage is negative evidence: a successful read bounds an outage, but does
//! not prove what happened inside it. Keep the uncovered milliseconds, not a
//! sampling grid. The journal calls track before moving any source cursor.
use super::{
    equal_percent, Activity, Evidence, Point, Scan, GUARD, POLL_GAP, RESET_JITTER_MS,
    STALE_OPEN_MS, WEEK,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::{borrow::Cow, collections::HashSet};

pub(super) fn is_stale_open(log: &Evidence, start: i64, end: i64, now: i64) -> bool {
    end == i64::MAX
        && start > 0
        && now.saturating_sub(start) > STALE_OPEN_MS
        && !log.active_open.contains(&start)
}

pub(super) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS quota_gaps (
           identity_key TEXT NOT NULL, source TEXT NOT NULL, first_ms INTEGER NOT NULL,
           last_ms INTEGER, pending_ms INTEGER, reset_ms INTEGER, first_used REAL, last_used REAL,
           pending_digest TEXT,
           PRIMARY KEY(identity_key,source,first_ms)
         ) WITHOUT ROWID;",
    )?;
    // Old pending_ms values identify a time, not a request. Leave their
    // digest NULL: a later scan cannot retroactively establish ownership.
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('quota_gaps') WHERE name='pending_digest')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        db.execute_batch("ALTER TABLE quota_gaps ADD COLUMN pending_digest TEXT")?;
    }
    Ok(())
}

pub(super) struct Gaps {
    missing: Activity,
    pub(super) changed_from: Option<i64>,
}

impl Gaps {
    pub(super) fn overlaps(&self, start: i64, end: i64) -> bool {
        self.missing.overlaps(start, end)
    }
}

pub(super) fn complete(evidence: &Evidence, now: i64) -> bool {
    evidence.complete
        && evidence.activity.iter().all(|&(a, b)| {
            a > 0
                && a <= now
                && (is_stale_open(evidence, a, b, now) || (a <= b && b <= now && b != i64::MAX))
        })
        && evidence
            .conflicts
            .iter()
            .all(|&(a, b)| a > 0 && a <= b && b <= now && b != i64::MAX)
        && evidence.points.iter().all(|p| p.valid(now))
}

struct Gap {
    first: i64,
    last: Option<i64>, // NULL until the source next succeeds
    pending: Pending,
    reset: Option<i64>,
    left: Option<f64>,
    right: Option<f64>,
}

// Keep the original (pending_ms, digest) representation for one request.
// Multiple credentials are stored as one sorted JSON array in that same
// column. Old binaries cannot mistake it for a single request digest.
type Pending = Vec<(i64, String)>;

fn stored_pending(start: Option<i64>, digest: Option<String>) -> Pending {
    let Some((start, digest)) = start.zip(digest) else {
        return Vec::new();
    };
    if !digest.starts_with('[') {
        return vec![(start, digest)];
    }
    serde_json::from_str::<Pending>(&digest)
        .ok()
        .filter(|set| set.len() > 1 && set[0].0 == start && set.is_sorted())
        .unwrap_or_default()
}

fn encode_pending(set: &[(i64, String)]) -> rusqlite::Result<Option<Cow<'_, str>>> {
    match set {
        [] => Ok(None),
        [(_, digest)] => Ok(Some(Cow::Borrowed(digest))),
        _ => serde_json::to_string(set)
            .map(|json| Some(Cow::Owned(json)))
            .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err))),
    }
}

// Matching the millisecond alone would allow another session's completion
// to fill this gap. The linked completion must itself be a recorded activity.
fn closed(log: &Evidence, since: i64, digest: &str, now: i64) -> bool {
    let mut matches = log.links.iter().filter(|(_, _, key)| key == digest);
    let Some(&(start, end, _)) = matches.next() else {
        return false;
    };
    !digest.trim().is_empty()
        && start == since
        && since < end
        && end <= now
        && matches.next().is_none()
        && log.activity.contains(&(since, end))
        && !log.conflicts.iter().any(|&(a, b)| a <= end && b >= since)
}

// One attributable trace must cover both real wham endpoints and all the
// time between them. Never stitch together unrelated resets or sources.
fn bridges(points: &[Point], gap: &Gap) -> bool {
    let (Some(reset), Some(left), Some(right), Some(last)) =
        (gap.reset, gap.left, gap.right, gap.last)
    else {
        return false;
    };
    let a = gap.first - 1;
    let b = last + 1;
    let trace =
        &points[points.partition_point(|p| p.at_ms < a)..points.partition_point(|p| p.at_ms <= b)];
    if !trace
        .iter()
        .all(|p| p.reset_ms.abs_diff(reset) <= RESET_JITTER_MS as u64)
    {
        return false;
    }
    trace
        .first()
        .is_some_and(|p| p.at_ms == a && equal_percent(p.percent, left))
        && trace
            .last()
            .is_some_and(|p| p.at_ms == b && equal_percent(p.percent, right))
        && trace.iter().any(|p| a < p.at_ms && p.at_ms < b)
        && trace.windows(2).all(|w| {
            w[1].at_ms - w[0].at_ms <= POLL_GAP
                && (equal_percent(w[0].percent, w[1].percent)
                    || (w[1].at_ms > w[0].at_ms && w[1].percent > w[0].percent))
        })
}

// Match the multiset of actual open activities, not just their minimum.
// Parallel sessions can have the same millisecond; only distinct request
// digests can account for each of them.
fn pending_requests(log: &Evidence, now: i64) -> Option<Pending> {
    if !log.complete || !log.points.iter().all(|p| p.valid(now)) {
        return None;
    }
    let mut starts = Vec::new();
    for &(a, b) in &log.activity {
        if a <= 0 || a > now || b < a || (b != i64::MAX && b > now) {
            return None;
        }
        if b == i64::MAX && !is_stale_open(log, a, b, now) {
            starts.push(a);
        }
    }
    starts.sort_unstable();
    let &first = starts.first()?;
    if log
        .conflicts
        .iter()
        .any(|&(a, b)| a <= 0 || a > b || b >= first)
    {
        return None;
    }
    let mut pending = Vec::with_capacity(starts.len());
    let mut keys = HashSet::with_capacity(starts.len());
    for (a, b, digest) in &log.links {
        if *b == i64::MAX && !is_stale_open(log, *a, *b, now) {
            if digest.trim().is_empty() || !keys.insert(digest) {
                return None;
            }
            pending.push((*a, digest.clone()));
        }
    }
    // An unlinked finite copy at the same start is ambiguous; another
    // explicitly linked parallel completion is not.
    if log.activity.iter().any(|&(a, b)| {
        b != i64::MAX
            && starts.binary_search(&a).is_ok()
            && !log
                .links
                .iter()
                .any(|(start, end, key)| (*start, *end) == (a, b) && !key.trim().is_empty())
    }) {
        return None;
    }
    pending.sort_unstable();
    if !pending.iter().map(|p| p.0).eq(starts)
        || log.links.iter().any(|(a, b, digest)| {
            (*b != i64::MAX || is_stale_open(log, *a, *b, now)) && keys.contains(digest)
        })
    {
        return None;
    }
    Some(pending)
}

// An older bounded outage at the same millisecond must survive unchanged.
// Only skip instants already covered by those rows, not the time between.
fn free_boundary(gaps: &[Gap], mut first: i64) -> i64 {
    while gaps
        .iter()
        .any(|gap| gap.first == first && gap.last.is_some())
    {
        first += 1;
    }
    first
}

// Reuse each source's ordered samples for all missing intervals. Late input
// can arrive out of order, but the ordinary ordered path needs no copy.
fn ordered(points: &[Point]) -> std::borrow::Cow<'_, [Point]> {
    if points.is_sorted_by_key(|p| p.at_ms) {
        return std::borrow::Cow::Borrowed(points);
    }
    let mut ordered = points.to_vec();
    ordered.sort_unstable_by_key(|p| p.at_ms);
    std::borrow::Cow::Owned(ordered)
}

// A transport or mapping failure returns before any local logs are scanned.
// Record only the unavailable server; neither success clocks nor log cursors
// advance. A later proven bridge replays the revoked suffix via changed_from.
pub(in crate::providers::codex) fn wham_loss(
    db: &Connection,
    id: &str,
    now: i64,
) -> rusqlite::Result<()> {
    let gaps = track_sources(db, id, now, None, [])?;
    db.execute(
        "INSERT INTO quota_coverage(identity_key,source,through_ms,checked_ms,complete,epoch)
         VALUES(?1,'wham',NULL,?2,0,0)
         ON CONFLICT(identity_key,source) DO UPDATE SET
           checked_ms=excluded.checked_ms,complete=0,epoch=epoch+1",
        params![id, now],
    )?;
    if let Some(first) = gaps.changed_from {
        db.execute(
            "UPDATE quota_steps SET shadow_pp=0,issue=coalesce(issue,'incompleteCoverage')
             WHERE identity_key=?1 AND shadow_pp>0 AND b>=?2",
            params![id, first - GUARD],
        )?;
    }
    Ok(())
}

pub(super) fn track(db: &Connection, id: &str, scan: &Scan<'_>) -> rusqlite::Result<Gaps> {
    let now = scan.now;
    let live = match scan.live {
        [p] if p.at_ms == now && p.valid(now) => Some(*p),
        _ => None,
    };
    track_sources(
        db,
        id,
        now,
        live,
        [
            ("codex_jsonl", scan.codex),
            ("omp_history", scan.omp),
            ("pi", scan.pi),
        ],
    )
}

fn track_sources<const N: usize>(
    db: &Connection,
    id: &str,
    now: i64,
    live: Option<Point>,
    logs: [(&str, &Evidence); N],
) -> rusqlite::Result<Gaps> {
    // through_ms for wham, unlike the latest event in a replay, identifies
    // a real successful receipt. A failed call updates checked_ms only.
    let previous = db
        .query_row(
            "SELECT c.checked_ms,c.through_ms,q.reset_ms,q.used_percent
             FROM quota_coverage c LEFT JOIN quota_observations q
               ON q.identity_key=c.identity_key AND q.source=c.source AND q.event_ms=c.through_ms
             WHERE c.identity_key=?1 AND c.source='wham'",
            [id],
            |row| {
                let receipt = match row.get::<_, Option<i64>>(1)? {
                    Some(at_ms) => Some(Point {
                        at_ms,
                        reset_ms: row.get(2)?,
                        percent: row.get(3)?,
                    }),
                    None => None,
                };
                Ok((row.get::<_, i64>(0)?, receipt))
            },
        )
        .optional()?;
    let prior = previous.and_then(|(_, p)| p);
    let new_week =
        live.filter(|p| p.percent == 0.0 && previous.is_some_and(|(at, _)| at < p.reset_ms - WEEK));
    let missed = live.zip(prior).is_some_and(|(p, old)| {
        old.reset_ms.abs_diff(p.reset_ms) <= RESET_JITTER_MS as u64
            && p.at_ms - old.at_ms > POLL_GAP
            && p.percent > old.percent
            && !equal_percent(old.percent, p.percent)
    });
    let sources = logs.map(|(name, e)| (name, e, complete(e, now)));
    let mut read = db.prepare(
        "SELECT first_ms,last_ms,pending_ms,reset_ms,first_used,last_used,pending_digest FROM quota_gaps
         WHERE identity_key=?1 AND source=?2",
    )?;
    let mut traces = None;
    let mut missing = Vec::new();
    let mut changed_from = None;
    let mut changed = |at: i64| {
        changed_from = Some(changed_from.map_or(at, |t: i64| t.min(at)));
    };
    for (name, log, ok) in sources
        .iter()
        .map(|&(name, e, ok)| (name, Some(e), ok))
        .chain([("wham", None, live.is_some())])
    {
        let mut gaps = read
            .query_map(params![id, name], |r| {
                Ok(Gap {
                    first: r.get(0)?,
                    last: r.get(1)?,
                    pending: stored_pending(r.get(2)?, r.get(6)?),
                    reset: r.get(3)?,
                    left: r.get(4)?,
                    right: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let existing = gaps.len();
        let mut pending = log
            .filter(|_| !ok)
            .and_then(|log| pending_requests(log, now))
            .unwrap_or_default();
        let earliest_open = match pending.first() {
            Some((start, _)) => Some(*start),
            None => log.filter(|_| !ok).and_then(|e| {
                e.activity
                    .iter()
                    .filter_map(|&(a, b)| {
                        (a > 0 && b == i64::MAX && !is_stale_open(e, a, b, now)).then_some(a)
                    })
                    .min()
            }),
        };
        if (!ok || (log.is_none() && missed)) && gaps.iter().all(|g| g.last.is_some()) {
            let mut gap = Gap {
                first: now,
                last: None,
                pending: Vec::new(),
                reset: None,
                left: None,
                right: None,
            };
            if log.is_some() {
                let checked = db
                    .query_row(
                        "SELECT checked_ms FROM quota_coverage WHERE identity_key=?1 AND source=?2",
                        params![id, name],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?;
                gap.first = checked.map_or(now - WEEK, |at| (at + 1).min(now));
                if let Some(start) = earliest_open {
                    gap.first = gap.first.min(start);
                }
                let first = free_boundary(&gaps, gap.first);
                if first == gap.first {
                    gap.pending = std::mem::take(&mut pending);
                }
                gap.first = first;
            } else if let Some(p) = prior {
                gap.first = (p.at_ms + 1).min(now);
                gap.reset = Some(p.reset_ms);
                gap.left = Some(p.percent);
            }
            gaps.push(gap);
        }
        let earlier = earliest_open.map(|start| free_boundary(&gaps, start));
        for (index, mut gap) in gaps.into_iter().enumerate() {
            let new = index == existing;
            let bounding = ok && gap.last.is_none();
            // Never upgrade an uncredentialed outage, even if every later
            // scan can account for its own open turns.
            let mut proof_changed = false;
            if let Some(start) = earlier.filter(|&a| gap.last.is_none() && a < gap.first) {
                db.execute(
                    "UPDATE quota_gaps SET first_ms=?4
                     WHERE identity_key=?1 AND source=?2 AND first_ms=?3",
                    params![id, name, gap.first, start],
                )?;
                gap.first = start;
                changed(start);
            }
            if !new
                && !ok
                && gap.last.is_none()
                && !gap.pending.is_empty()
                && gap.pending != pending
            {
                // A,B -> B,C is still attributable only if this scan
                // explicitly closes A. A failed read revokes all proof.
                let continuous = !pending.is_empty()
                    && log.is_some_and(|e| {
                        gap.pending.iter().all(|request| {
                            pending.binary_search(request).is_ok()
                                || closed(e, request.0, &request.1, now)
                        })
                    });
                gap.pending = if continuous {
                    std::mem::take(&mut pending)
                } else {
                    Vec::new()
                };
                proof_changed = true;
            }
            if bounding {
                // The successful instant itself is not missing. A fresh zero
                // in a different week cannot inherit an earlier outage.
                gap.last = Some((new_week.map_or(now, |p| p.reset_ms - WEEK) - 1).max(gap.first));
                if let Some(p) = live.filter(|p| {
                    gap.reset
                        .is_some_and(|r| p.reset_ms.abs_diff(r) <= RESET_JITTER_MS as u64)
                }) {
                    gap.right = Some(p.percent);
                }
            }
            let repaired = ok
                && match log {
                    Some(e) => {
                        let count = gap.pending.len();
                        gap.pending.retain(|(a, key)| !closed(e, *a, key, now));
                        proof_changed |= gap.pending.len() != count;
                        count != 0 && gap.pending.is_empty()
                    }
                    None => traces
                        .get_or_insert_with(|| {
                            sources
                                .map(|(_, e, valid)| ordered(if valid { &e.points } else { &[] }))
                        })
                        .iter()
                        .any(|points| bridges(points, &gap)),
                };
            if repaired {
                if !new {
                    db.execute(
                        "DELETE FROM quota_gaps WHERE identity_key=?1 AND source=?2 AND first_ms=?3",
                        params![id, name, gap.first],
                    )?;
                    changed(gap.first);
                }
                continue;
            }
            if new || bounding || proof_changed {
                db.execute(
                    "INSERT OR REPLACE INTO quota_gaps
                     (identity_key,source,first_ms,last_ms,pending_ms,reset_ms,first_used,last_used,pending_digest)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![
                        id,
                        name,
                        gap.first,
                        gap.last,
                        gap.pending.first().map(|(a, _)| *a),
                        gap.reset,
                        gap.left,
                        gap.right,
                        encode_pending(&gap.pending)?.as_deref()
                    ],
                )?;
                if new {
                    changed(gap.first);
                }
            }
            missing.push((gap.first, gap.last.unwrap_or(i64::MAX)));
        }
    }
    missing.sort_unstable();
    Ok(Gaps {
        missing: Activity::new(missing),
        changed_from,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::codex::observations::{initialize, observe};

    const START: i64 = 1_800_000_000_000;
    const OPEN: i64 = i64::MAX;

    fn log(turns: &[(i64, i64, &str)]) -> Evidence {
        let mut e = Evidence {
            complete: true,
            ..Evidence::default()
        };
        for &(a, b, key) in turns {
            let start = START + a;
            let end = if b == OPEN { OPEN } else { START + b };
            e.activity.push((start, end));
            e.links.push((start, end, key.into()));
        }
        e
    }

    fn poll(db: &Connection, ms: i64, omp: &Evidence) {
        let now = START + ms;
        let idle = log(&[]);
        observe(
            db,
            "account",
            Scan {
                now,
                live: &[Point {
                    at_ms: now,
                    reset_ms: START + WEEK,
                    percent: 0.0,
                }],
                codex: &idle,
                omp,
                pi: &idle,
            },
        )
        .unwrap();
    }

    fn gaps(db: &Connection) -> Vec<(i64, Option<i64>)> {
        db.prepare(
            "SELECT first_ms,last_ms FROM quota_gaps
             WHERE identity_key='account' AND source='omp_history' ORDER BY first_ms",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    #[test]
    fn an_old_metered_turn_stays_pending_until_its_own_completion() {
        let db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        poll(&db, 0, &log(&[]));
        let now = STALE_OPEN_MS + 20;
        let mut pending = log(&[(2, OPEN, "long")]);
        pending.active_open.insert(START + 2);
        assert!(!complete(&pending, START + now));
        poll(&db, now, &pending);
        assert_eq!(gaps(&db), [(START + 1, None)]);
        poll(&db, now + 10, &log(&[(2, now + 5, "other")]));
        assert_eq!(gaps(&db), [(START + 1, Some(START + now + 9))]);
        poll(&db, now + 20, &log(&[(2, now + 15, "long")]));
        assert!(gaps(&db).is_empty());
    }

    #[test]
    fn parallel_turnover_is_proven_across_polls_and_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        {
            let db = Connection::open(&path).unwrap();
            initialize(&db).unwrap();
            poll(&db, 0, &log(&[]));
            poll(&db, 10, &log(&[(2, OPEN, "B"), (2, OPEN, "A")]));
            assert_eq!(gaps(&db), [(START + 1, None)]);
        }
        let db = Connection::open(&path).unwrap();
        initialize(&db).unwrap();
        poll(
            &db,
            20,
            &log(&[(2, 11, "A"), (12, OPEN, "C"), (2, OPEN, "B")]),
        );
        poll(&db, 30, &log(&[(2, 22, "B"), (12, OPEN, "C")]));
        assert_eq!(gaps(&db), [(START + 1, None)]);
        let through: i64 = db
            .query_row(
                "SELECT through_ms FROM quota_coverage WHERE source='omp_history'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(through, START);
        poll(&db, 40, &log(&[(12, 35, "C")]));
        assert!(gaps(&db).is_empty());
    }

    #[test]
    fn every_open_member_needs_its_own_uncontradicted_closure() {
        for case in [
            "missing",
            "changed",
            "duplicate",
            "anonymous",
            "failed",
            "conflict",
            "lost",
        ] {
            let db = Connection::open_in_memory().unwrap();
            initialize(&db).unwrap();
            poll(&db, 0, &log(&[]));
            let opens = log(&[(1, OPEN, "A"), (3, OPEN, "B")]);
            poll(&db, 10, &opens);
            let mut next = opens;
            let mut closed = log(&[(1, 22, "A"), (3, 22, "B")]);
            match case {
                "missing" => {
                    closed.links.pop();
                }
                "changed" => closed = log(&[(1, 22, "A"), (4, 22, "B")]),
                "duplicate" => next.links[1].2 = "A".into(),
                "anonymous" => {
                    next.links.pop();
                }
                "failed" => next.complete = false,
                "conflict" => next.conflicts.push((START + 3, START + 4)),
                "lost" => next = log(&[(3, OPEN, "B")]),
                _ => unreachable!(),
            }
            poll(&db, 20, &next);
            poll(&db, 30, &closed);
            assert_eq!(gaps(&db), [(START + 1, Some(START + 29))], "{case}");
            if case == "missing" || case == "changed" {
                poll(&db, 40, &log(&[(3, 22, "B")]));
                assert!(gaps(&db).is_empty(), "{case}");
            } else {
                poll(&db, 40, &closed);
                assert_eq!(gaps(&db), [(START + 1, Some(START + 29))], "{case}");
            }
        }
    }

    #[test]
    fn an_unproven_gap_is_only_bounded_and_cannot_be_overwritten() {
        let db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        poll(&db, 0, &log(&[]));
        poll(&db, 10, &Evidence::default());
        let opens = log(&[(1, OPEN, "a"), (3, OPEN, "b")]);
        let closed = log(&[(1, 25, "a"), (3, 25, "b")]);
        poll(&db, 20, &opens);
        assert_eq!(gaps(&db), [(START + 1, None)]);
        poll(&db, 30, &closed);
        assert_eq!(gaps(&db), [(START + 1, Some(START + 29))]);
        poll(&db, 40, &opens);
        poll(&db, 50, &closed);
        assert_eq!(gaps(&db)[0], (START + 1, Some(START + 29)));
        assert_eq!(gaps(&db).last().unwrap().1, Some(START + 49));
    }

    fn point(ms: i64) -> Point {
        Point {
            at_ms: START + ms,
            reset_ms: START + WEEK,
            percent: 0.0,
        }
    }

    fn idle() -> Evidence {
        Evidence {
            complete: true,
            ..Evidence::default()
        }
    }

    fn record(db: &Connection, live: Point, codex: &Evidence) {
        observe(
            db,
            "a",
            Scan {
                now: live.at_ms,
                live: &[live],
                codex,
                omp: &idle(),
                pi: &idle(),
            },
        )
        .unwrap();
    }

    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        initialize(&db).unwrap();
        record(&db, point(0), &idle());
        db
    }

    #[test]
    fn unreadable_then_empty_is_bounded_not_repaired_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.db");
        {
            let db = Connection::open(&path).unwrap();
            initialize(&db).unwrap();
            record(&db, point(0), &idle());
            record(&db, point(15_000), &Evidence::default());
        }
        let db = Connection::open(&path).unwrap();
        initialize(&db).unwrap();
        record(&db, point(30_000), &idle());
        let scan = Scan {
            now: START + 45_000,
            live: &[point(45_000)],
            codex: &idle(),
            omp: &idle(),
            pi: &idle(),
        };
        let gaps = track(&db, "a", &scan).unwrap();
        assert_eq!(gaps.changed_from, None);
        assert!(!gaps.overlaps(START, START));
        assert!(gaps.overlaps(START + 1, START + 1));
        assert!(gaps.overlaps(START + 29_999, START + 29_999));
        assert!(!gaps.overlaps(START + 30_000, scan.now));
        assert!(!track(&db, "b", &scan).unwrap().overlaps(START, scan.now));
    }

    fn linked(a: i64, b: i64, digest: &str) -> Evidence {
        Evidence {
            activity: vec![(a, b)],
            links: vec![(a, b, digest.into())],
            ..idle()
        }
    }

    #[test]
    fn an_earlier_pending_turn_extends_an_open_failure_across_weeks_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        // A recent (<2h) open turn extends an open failure; stale abandoned turns (>2h) do not.
        let start = START - 30 * 60_000;
        {
            let db = Connection::open(&path).unwrap();
            initialize(&db).unwrap();
            record(&db, point(0), &idle());
            record(&db, point(15_000), &Evidence::default());
            let pending = linked(start, i64::MAX, "late");
            let scan = Scan {
                now: START + 30_000,
                live: &[point(30_000)],
                codex: &pending,
                omp: &idle(),
                pi: &idle(),
            };
            let widened = track(&db, "a", &scan).unwrap();
            assert_eq!(widened.changed_from, Some(start));
            assert!(!widened.overlaps(start - WEEK, start - 1));
            assert!(widened.overlaps(start, start));
            assert_eq!(track(&db, "a", &scan).unwrap().changed_from, None);
            record(&db, point(30_000), &pending);
            // Both files are now gone. The earlier range is still unverified.
            record(&db, point(45_000), &idle());
        }
        let db = Connection::open(&path).unwrap();
        initialize(&db).unwrap();
        let gaps = track(
            &db,
            "a",
            &Scan {
                now: START + 60_000,
                live: &[point(60_000)],
                codex: &linked(start, START + 35_000, "late"),
                omp: &idle(),
                pi: &idle(),
            },
        )
        .unwrap();
        assert_eq!(gaps.changed_from, None);
        assert!(!gaps.overlaps(start - WEEK, start - 1));
        assert!(gaps.overlaps(start, start));
        assert!(gaps.overlaps(START + 44_999, START + 44_999));
        assert!(!gaps.overlaps(START + 45_000, START + 60_000));
        // A stale open turn older than STALE_OPEN_MS (>2h) never blocks coverage.
        let stale = linked(START - WEEK, i64::MAX, "abandoned");
        assert!(complete(&stale, START + 60_000));
    }

    #[test]
    fn a_later_request_at_the_same_start_cannot_replace_an_unproven_read() {
        let db = db();
        let start = START + 1;
        record(&db, point(15_000), &Evidence::default());
        record(&db, point(30_000), &idle());
        record(&db, point(45_000), &linked(start, i64::MAX, "late"));
        let gaps = track(
            &db,
            "a",
            &Scan {
                now: START + 60_000,
                live: &[point(60_000)],
                codex: &linked(start, START + 50_000, "late"),
                omp: &idle(),
                pi: &idle(),
            },
        )
        .unwrap();
        assert!(gaps.overlaps(start, start));
        assert!(gaps.overlaps(START + 15_000, START + 15_000));
        assert!(!gaps.overlaps(START, START));
    }

    #[test]
    fn only_the_missing_request_can_complete_its_source_interval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let db = Connection::open(&path).unwrap();
        initialize(&db).unwrap();
        record(&db, point(0), &idle());
        let since = START + 5000;
        let request = |a, b| linked(a, b, "session-x/request-1");
        let pending = request(since, i64::MAX);
        assert!(!complete(&pending, START + 15_000));
        record(&db, point(15_000), &pending);
        drop(db);
        let db = Connection::open(&path).unwrap();
        initialize(&db).unwrap();
        record(&db, point(30_000), &idle());
        let closure = request(since, START + 20_000);
        let check = |log: &Evidence| {
            track(
                &db,
                "a",
                &Scan {
                    now: START + 45_000,
                    live: &[point(45_000)],
                    codex: log,
                    omp: &closure,
                    pi: &idle(),
                },
            )
            .unwrap()
        };
        for other in [
            request(since, since),
            request(since + 1, START + 20_000),
            linked(since, START + 20_000, "session-y/request-1"),
            linked(since, START + 20_000, "session-x/request-2"),
            Evidence {
                links: vec![],
                ..closure.clone()
            },
            Evidence {
                activity: vec![],
                ..closure.clone()
            },
        ] {
            let missing = check(&other);
            assert!(missing.overlaps(since, since));
            assert_eq!(missing.changed_from, None);
        }
        let repaired = check(&closure);
        assert!(!repaired.overlaps(START, START + 45_000));
        assert_eq!(repaired.changed_from, Some(START + 1));
        assert_eq!(check(&closure).changed_from, None);
    }

    #[test]
    fn an_open_range_without_one_verified_request_cannot_be_repaired() {
        let since = START + 5000;
        let open = linked(since, i64::MAX, "x");
        for log in [
            Evidence {
                links: vec![],
                ..open.clone()
            },
            linked(since, i64::MAX, " "),
            Evidence {
                links: vec![(since, i64::MAX, "x".into()), (since, i64::MAX, "y".into())],
                ..open.clone()
            },
            Evidence {
                activity: vec![(since, i64::MAX), (since + 1, START + 20_000)],
                ..open
            },
        ] {
            let db = db();
            record(&db, point(15_000), &log);
            let gaps = track(
                &db,
                "a",
                &Scan {
                    now: START + 30_000,
                    live: &[point(30_000)],
                    codex: &linked(since, START + 20_000, "x"),
                    omp: &idle(),
                    pi: &idle(),
                },
            )
            .unwrap();
            assert!(gaps.overlaps(since, since));
        }
    }

    #[test]
    fn legacy_pending_milliseconds_are_not_request_credentials() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE quota_gaps (
                identity_key TEXT NOT NULL, source TEXT NOT NULL, first_ms INTEGER NOT NULL,
                last_ms INTEGER, pending_ms INTEGER, reset_ms INTEGER, first_used REAL, last_used REAL,
                PRIMARY KEY(identity_key,source,first_ms)
             ) WITHOUT ROWID;",
        ).unwrap();
        let since = START + 5000;
        db.execute(
            "INSERT INTO quota_gaps(identity_key,source,first_ms,pending_ms)
             VALUES('a','codex_jsonl',?1,?1)",
            [since],
        )
        .unwrap();
        initialize(&db).unwrap();
        let gaps = track(
            &db,
            "a",
            &Scan {
                now: START + 30_000,
                live: &[point(30_000)],
                codex: &linked(since, START + 20_000, "x"),
                omp: &idle(),
                pi: &idle(),
            },
        )
        .unwrap();
        assert!(gaps.overlaps(since, since));
    }

    #[test]
    fn future_native_and_pi_activities_cannot_advance_silence_or_backfill_it_later() {
        let due = START + 30_000;
        for (source, start) in [("codex_jsonl", START + 1000), ("pi", due)] {
            let db = db();
            let log = Evidence {
                activity: vec![(start, due)],
                ..idle()
            };
            let empty = idle();
            let poll = |ms| {
                observe(
                    &db,
                    "a",
                    Scan {
                        now: START + ms,
                        live: &[point(ms)],
                        codex: if source == "codex_jsonl" {
                            &log
                        } else {
                            &empty
                        },
                        omp: &empty,
                        pi: if source == "pi" { &log } else { &empty },
                    },
                )
                .unwrap()
            };
            let clock = || {
                db.query_row(
                "SELECT complete,through_ms FROM quota_coverage WHERE identity_key='a' AND source=?1",
                [source], |r| Ok((r.get::<_,bool>(0)?,r.get::<_,i64>(1)?))
            ).unwrap()
            };
            poll(15_000);
            assert_eq!(clock(), (false, START));
            poll(30_000);
            assert_eq!(clock(), (true, due));
            let missing = track(
                &db,
                "a",
                &Scan {
                    now: START + 45_000,
                    live: &[point(45_000)],
                    codex: &empty,
                    omp: &empty,
                    pi: &empty,
                },
            )
            .unwrap();
            assert!(missing.overlaps(START + 15_000, START + 15_000));
            assert!(!missing.overlaps(due, due));
        }
    }

    #[test]
    fn completion_cannot_repair_a_concurrent_read_failure_after_reopen() {
        let since = START + 5_000;
        for previously_pending in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("journal.db");
            {
                let db = Connection::open(&path).unwrap();
                initialize(&db).unwrap();
                record(&db, point(0), &idle());
                let mut log = linked(since, i64::MAX, "x");
                if previously_pending {
                    record(&db, point(10_000), &log);
                }
                // One file still has its open turn, another failed to read.
                log.complete = false;
                record(&db, point(15_000), &log);
            }
            let db = Connection::open(&path).unwrap();
            initialize(&db).unwrap();
            // The unreadable file disappeared. Only the other file closed.
            let recovered = linked(since, START + 20_000, "x");
            record(&db, point(30_000), &recovered);
            let timeline = observe(
                &db,
                "a",
                Scan {
                    now: START + 45_000,
                    live: &[point(45_000)],
                    codex: &recovered,
                    omp: &idle(),
                    pi: &idle(),
                },
            )
            .unwrap();
            let estimate = &timeline.estimates[&(START + WEEK)];
            assert_eq!(estimate.reason, Some("incompleteCoverage"));
            assert_eq!(estimate.external, None);
        }
    }

    #[test]
    fn failed_fetch_keeps_source_clocks_and_needs_a_real_bridge_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        {
            let db = Connection::open(&path).unwrap();
            initialize(&db).unwrap();
            record(&db, point(0), &idle());
            wham_loss(&db, "a", START + 15_000).unwrap();
            wham_loss(&db, "a", START + 16_000).unwrap();
        }
        let db = Connection::open(&path).unwrap();
        initialize(&db).unwrap();
        let clocks = db
            .query_row(
                "SELECT count(*) FROM quota_coverage WHERE identity_key='a' AND through_ms=?1
               AND ((source='wham' AND checked_ms=?2 AND NOT complete AND epoch>0)
                 OR (source<>'wham' AND checked_ms=?1 AND complete AND epoch=0))",
                params![START, START + 16_000],
                |r| r.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(clocks, 4);
        record(&db, point(30_000), &idle());
        let next = |ms, log: &Evidence| {
            observe(
                &db,
                "a",
                Scan {
                    now: START + ms,
                    live: &[point(ms)],
                    codex: log,
                    omp: &idle(),
                    pi: &idle(),
                },
            )
            .unwrap()
        };
        let reset = START + WEEK;
        assert_eq!(
            next(45_000, &idle()).estimates[&reset].reason,
            Some("incompleteCoverage")
        );
        let trace = Evidence {
            points: vec![point(0), point(15_000), point(30_000)],
            ..idle()
        };
        assert_eq!(next(60_000, &trace).estimates[&reset].external, Some(0.0));
    }

    #[test]
    fn wham_only_failure_does_not_shorten_a_subsequent_log_outage() {
        let db = db();
        wham_loss(&db, "a", START + 15_000).unwrap();
        record(&db, point(30_000), &Evidence::default());
        let trace = Evidence {
            points: vec![point(0), point(15_000), point(30_000)],
            ..idle()
        };
        let gaps = track(
            &db,
            "a",
            &Scan {
                now: START + 45_000,
                live: &[point(45_000)],
                codex: &trace,
                omp: &idle(),
                pi: &idle(),
            },
        )
        .unwrap();
        assert!(gaps.overlaps(START + 1, START + 1));
        assert!(gaps.overlaps(START + 44_999, START + 44_999));
    }

    #[test]
    fn loss_revokes_only_candidates_touching_the_closed_guard() {
        let db = db();
        for (ms, percent) in [(15_000, 2.), (30_000, 5.), (330_000, 5.), (630_000, 5.)] {
            record(
                &db,
                Point {
                    percent,
                    ..point(ms)
                },
                &idle(),
            );
        }
        let external = || {
            db.query_row(
                "SELECT sum(shadow_pp) FROM quota_steps WHERE identity_key='a'",
                [],
                |row| row.get::<_, f64>(0),
            )
            .unwrap()
        };
        assert_eq!(external(), 5.);
        // An error in the same millisecond touches just the second guard.
        wham_loss(&db, "a", START + 630_000).unwrap();
        assert_eq!(external(), 2.);
    }

    #[test]
    fn flat_outage_needs_one_complete_generation_matched_trace() {
        // A zero-change poll gap (0% -> 0%) does not create a coverage gap at all.
        let flat = db();
        let last = 2 * POLL_GAP;
        record(&flat, point(last), &idle());
        let no_gap = track(
            &flat,
            "a",
            &Scan {
                now: START + last + 15_000,
                live: &[point(last + 15_000)],
                codex: &idle(),
                omp: &idle(),
                pi: &idle(),
            },
        )
        .unwrap();
        assert!(!no_gap.overlaps(START + POLL_GAP, START + POLL_GAP));

        // When usage actually increased across the gap (0% -> 5%), bridging requires
        // one complete generation-matched trace.
        let db = db();
        let end_pt = Point {
            percent: 5.0,
            ..point(last)
        };
        record(&db, end_pt, &idle());
        let check = |points, complete| {
            track(
                &db,
                "a",
                &Scan {
                    now: START + last + 15_000,
                    live: &[Point {
                        percent: 5.0,
                        ..point(last + 15_000)
                    }],
                    codex: &Evidence {
                        points,
                        complete,
                        ..Evidence::default()
                    },
                    omp: &idle(),
                    pi: &idle(),
                },
            )
            .unwrap()
        };
        let mid = Point {
            percent: 2.0,
            ..point(POLL_GAP)
        };
        let trace = || vec![point(0), end_pt, mid];
        for invalid in [
            vec![point(0), end_pt],
            vec![
                point(0),
                Point {
                    percent: 2.0,
                    ..point(POLL_GAP + 1)
                },
                end_pt,
            ],
            vec![
                point(0),
                Point {
                    reset_ms: mid.reset_ms + 30_000,
                    ..mid
                },
                end_pt,
            ],
            vec![
                point(0),
                mid,
                Point {
                    percent: 1.0,
                    ..mid
                },
                end_pt,
            ],
            vec![
                point(0),
                mid,
                Point {
                    percent: 1.0,
                    ..end_pt
                },
            ],
        ] {
            let missing = check(invalid, true);
            assert!(missing.overlaps(mid.at_ms, mid.at_ms));
            assert_eq!(missing.changed_from, None);
        }
        assert!(check(trace(), false).overlaps(mid.at_ms, mid.at_ms));
        let repaired = check(trace(), true);
        assert!(!repaired.overlaps(START, START + last));
        assert_eq!(repaired.changed_from, Some(START + 1));
    }

    #[test]
    fn explicit_loss_splits_even_regular_polls_but_not_the_next_zero_week() {
        let db = db();
        let idle = idle();
        let failed = Scan {
            now: START + 15_000,
            live: &[],
            codex: &idle,
            omp: &idle,
            pi: &idle,
        };
        let missing = track(&db, "a", &failed).unwrap();
        assert_eq!(missing.changed_from, Some(START + 1));
        assert!(missing.overlaps(START + 15_000, START + 15_000));
        let next = Point {
            at_ms: START + WEEK,
            reset_ms: START + 2 * WEEK,
            percent: 0.0,
        };
        let bounded = track(
            &db,
            "a",
            &Scan {
                now: next.at_ms,
                live: &[next],
                ..failed
            },
        )
        .unwrap();
        assert!(bounded.overlaps(START + 15_000, START + 15_000));
        assert!(!bounded.overlaps(next.at_ms, next.reset_ms));
    }
}
