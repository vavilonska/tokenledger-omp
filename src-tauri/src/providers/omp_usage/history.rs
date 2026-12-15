use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};

use crate::providers::codex::observations::{Evidence, Point};

// OMP updates the last row in-place within an hourly bucket. Revisit that
// bucket and an adjacent bucket, including late inserts behind the watermark.
const BUCKET_MS: i64 = 60 * 60 * 1000;

pub(super) fn read(
    db: &Connection,
    account: &str,
    now: DateTime<Utc>,
    since_ms: Option<i64>,
) -> rusqlite::Result<Evidence> {
    let mut evidence = Evidence {
        complete: true,
        ..Evidence::default()
    };
    let mut columns = db.prepare("PRAGMA main.table_info(usage_history)")?;
    let mut names = columns.query([])?;
    let mut has_history = false;
    let mut timestamp_nullable = true;
    // Only the durable history contains fetch-time samples. Never promote a
    // read of the latest-report cache to an observation at refresh time.
    let mut sql = String::from(
        "SELECT recorded_at, resets_at, used_fraction FROM main.usage_history
         WHERE +provider COLLATE BINARY = 'openai-codex' AND label COLLATE BINARY = '7 days'
           AND account_id COLLATE BINARY = ?1",
    );
    while let Some(row) = names.next()? {
        has_history = true;
        // Older profiles only identify the window by label. Where a meter
        // identifier is available require a main window, never a Spark meter.
        let mut name: String = row.get(1)?;
        name.make_ascii_lowercase();
        match name.as_str() {
            "recorded_at" => timestamp_nullable = !row.get::<_, bool>(3)?,
            "limit_id" => sql.push_str(
                " AND limit_id COLLATE BINARY IN ('openai-codex:primary','openai-codex:secondary')",
            ),
            "window_label" => {
                sql.push_str(" AND (window_label IS NULL OR window_label IN ('7 days', '7d'))")
            }
            "cached" => sql.push_str(" AND cached = 0"),
            "is_cached" => sql.push_str(" AND is_cached = 0"),
            _ => {}
        }
    }
    if !has_history {
        return Ok(evidence);
    }
    // The producer indexes recorded_at. A newly inserted older sample can
    // also be found via the rowid tail without reading the entire series.
    // SQLite's unary + disqualifies the provider-only prefix and unbounded
    // older-than predicate from index selection. Use the bounded time range
    // and rowid instead, even on a profile with no ANALYZE statistics.
    sql.push_str(" AND (recorded_at BETWEEN ?3 AND ?2");
    if timestamp_nullable {
        sql.push_str(" OR recorded_at IS NULL");
    }
    sql.push_str(
        " OR (+recorded_at < ?3 AND rowid > COALESCE((
                SELECT rowid FROM main.usage_history WHERE recorded_at >= ?3
                ORDER BY recorded_at LIMIT 1), 0)))
          ORDER BY recorded_at, resets_at, used_fraction",
    );
    let since = since_ms.map_or(i64::MIN, |ms| ms.saturating_sub(2 * BUCKET_MS));
    let mut statement = db.prepare(&sql)?;
    let mut rows = statement.query(params![account, now.timestamp_millis(), since])?;
    while let Some(row) = rows.next()? {
        let (Ok(at_ms), Ok(reset_ms), Ok(fraction)) = (
            row.get::<_, i64>(0),
            row.get::<_, i64>(1),
            row.get::<_, Option<f64>>(2),
        ) else {
            evidence.complete = false;
            continue;
        };
        let Some(fraction) = fraction else { continue };
        if !(0.0..=1.0).contains(&fraction)
            || at_ms < 1_000_000_000_000
            || reset_ms <= at_ms
            || DateTime::from_timestamp_millis(reset_ms).is_none()
        {
            evidence.complete = false;
            continue;
        }
        let point = Point {
            at_ms,
            reset_ms,
            percent: fraction * 100.0,
        };
        if evidence.points.last() != Some(&point) {
            evidence.points.push(point);
        }
    }
    Ok(evidence)
}

#[test]
fn impossible_fractions_are_not_early_exhaustion_receipts() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE usage_history(recorded_at INTEGER, resets_at INTEGER,
        used_fraction REAL, account_id TEXT, label TEXT, provider TEXT);
        INSERT INTO usage_history VALUES
        (1800000000000,1800604800000,0.07,'a','7 days','openai-codex'),
        (1800000001000,1800604800000,1.1,'a','7 days','openai-codex'),
        (1800000002000,1800604800000,-0.1,'a','7 days','openai-codex'),
        (1800000003000,1800604800000,0.9999999999999999,'a','7 days','openai-codex'),
        (1800000004000,1800604800000,1,'a','7 days','openai-codex');",
    )
    .unwrap();
    let log = read(
        &db,
        "a",
        DateTime::from_timestamp_millis(1800000004000).unwrap(),
        None,
    )
    .unwrap();
    assert!(!log.complete);
    assert_eq!(
        log.points.iter().map(|p| p.at_ms).collect::<Vec<_>>(),
        [1800000000000, 1800000003000, 1800000004000]
    );
    assert!(log.points[1].percent < 100.);
    assert_eq!(
        log.points.iter().find(|p| p.percent == 100.).unwrap().at_ms,
        1800000004000
    );
}
