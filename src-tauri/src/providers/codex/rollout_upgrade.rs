//! Codex can move a dated rollout to a flat archive before compressing it.
//! Both vanished names can still have independent, closed v5/v6 pricing vetoes.
use super::*;
use crate::storage::StorageError;
use rusqlite::{params, Connection, OptionalExtension};

fn active_name(plain: &Path) -> Option<PathBuf> {
    let archive = plain.parent()?;
    if archive.file_name()? != "archived_sessions" {
        return None;
    }
    let name = plain.file_name()?.to_str()?;
    let (date, _) = name.strip_prefix("rollout-")?.split_once('T')?;
    let date = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    Some(
        archive
            .parent()?
            .join("sessions")
            .join(date.format("%Y/%m/%d").to_string())
            .join(name),
    )
}

pub(super) fn reconcile(
    db: &Connection,
    (identity, owner): (&str, &str),
    packed: &Path,
    size: u64,
    days: &BTreeMap<i64, Day>,
    events: &[TokenEvent],
    corrections: &[(usize, Option<DateTime<Utc>>)],
) -> Result<(), StorageError> {
    let mut repairs = HashMap::new();
    let mut snapshots = HashSet::new();
    for &(index, placeholder) in corrections {
        let event = &events[index];
        let Some(key) = event.source_id.as_ref().filter(|_| event.usage_complete) else {
            continue;
        };
        let mut before = event.clone();
        before.usage_complete = false;
        before.cache_usage = None;
        repairs.insert(
            (event.timestamp.timestamp_millis(), key.as_str()),
            (
                usage_event_key(&before)?,
                usage_event_key(event)?,
                event.total,
            ),
        );
        if let Some(at) = placeholder {
            snapshots.insert((at.timestamp_millis(), at.timestamp_millis()));
        }
    }
    if repairs.is_empty() {
        return Ok(());
    }
    let plain = packed.with_extension("");
    for alias in std::iter::once(plain.as_path()).chain(active_name(&plain).as_deref()) {
        if !matches!(alias.try_exists(), Ok(false)) {
            continue;
        }
        let alias = alias.to_string_lossy();
        let Some(json) = db.query_row(
            "SELECT events_json FROM log_file_cache WHERE provider_id='codex' AND path=?1 AND size=?2",
            params![alias, size as i64], |row| row.get::<_, String>(0),
        ).optional()? else {
            continue;
        };
        let Ok(receipt) = serde_json::from_str::<Checkpoint>(&json) else {
            continue;
        };
        if receipt.schema_version != LOG_CACHE_SCHEMA_VERSION
            || !matches!(receipt.blocks_version, 5 | 6)
            || receipt.identity_hash != owner
            || !receipt.settled
        {
            continue;
        }
        // Compare the entire closed timeline, not just a matching filename or
        // one good event. Older creator-unaware receipts may lack claims and
        // quota points. Every veto not explained by this parser upgrade stays.
        let mut query =
            db.prepare("SELECT day,payload FROM codex_rollout_days WHERE owner=?1 AND path=?2")?;
        let mut rows = query.query(params![owner, alias])?;
        let mut matched = 0;
        let mut agrees = true;
        while let Some(row) = rows.next()? {
            let mut old: Day = serde_json::from_str(
                row.get_ref(1)?
                    .as_str()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
            )?;
            let empty = Day::default();
            let current = days.get(&row.get(0)?).unwrap_or(&empty);
            old.activity.retain(|span| !snapshots.contains(span));
            old.conflicts.retain(|span| !snapshots.contains(span));
            old.unpriced.retain(|(at, key)| {
                let fixed = repairs.contains_key(&(*at, key.as_str()));
                matched += usize::from(fixed);
                !fixed
            });
            for claim in &mut old.claims {
                if let Some((before, after, total)) =
                    repairs.get(&(claim.proof.at, claim.key.as_str()))
                {
                    if claim.proof.digest == *before && claim.proof.complete_total.is_none() {
                        claim.proof.digest.clone_from(after);
                        claim.proof.complete_total = Some(*total);
                    }
                }
            }
            // Completion handles are path-bound; never carry the old handle
            // over to the new path, even when its interval matches.
            if old.activity != current.activity
                || old.unpriced != current.unpriced
                || old.conflicts != current.conflicts
                || old.replays != current.replays
                || !old.facts.is_empty()
                || (!old.points.is_empty() && old.points != current.points)
                || (!old.claims.is_empty() && old.claims != current.claims)
                || (!old.links.is_empty()
                    && !old
                        .links
                        .iter()
                        .map(|v| (v.0, v.1))
                        .eq(current.links.iter().map(|v| (v.0, v.1))))
            {
                agrees = false;
                break;
            }
        }
        if !agrees || matched != repairs.len() {
            continue;
        }
        // Same transaction as the new checkpoint. Never touch journal rows
        // or another account's days. Reopen any sealed prefix for projection.
        db.execute(
            "DELETE FROM codex_rollout_days WHERE owner=?1 AND path=?2",
            params![owner, alias],
        )?;
        db.execute(
            "DELETE FROM log_file_cache WHERE provider_id='codex' AND path=?1 AND events_json=?2",
            params![alias, json],
        )?;
        db.execute(
            "DELETE FROM codex_archive WHERE identity_key=?1",
            [identity],
        )?;
    }
    Ok(())
}
