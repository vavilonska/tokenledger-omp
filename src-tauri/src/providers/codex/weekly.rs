use super::*;
use crate::storage::StorageError;
use rusqlite::Connection;
use std::collections::BTreeMap;

fn same_week(a: &StoredResetCycle, b: &StoredResetCycle) -> bool {
    a.cycle.started_at == b.cycle.started_at
        && a.cycle.scheduled_reset_at == b.cycle.scheduled_reset_at
}

fn finish(
    db: &Connection,
    id: &str,
    credit: bool,
    mut usage: UsageHistory,
    cycles: Vec<StoredResetCycle>,
) -> Result<UsageHistory, StorageError> {
    if !id.is_empty() {
        Storage::write_cycles_on(db, "codex", id, cycle_storage_key(credit), &cycles)?;
    }
    usage.weekly_cycles = cycles.into_iter().rev().map(|r| r.cycle).collect();
    Ok(usage)
}

// Relink only boundaries introduced by floating zero readings. The ledger
// still owns all requests (including extra-credit activity after exhaustion);
// replay them into the repaired span on both price bases.
fn remove_idle_cycles(
    db: &Connection,
    id: &str,
    key: &str,
    saved: &mut Vec<StoredResetCycle>,
    timeline: &observations::Timeline,
) -> rusqlite::Result<()> {
    if timeline.idle_resets.is_empty() {
        return Ok(());
    }
    // Storage returns newest first. Carry a chain of removed spans backwards
    // before deciding whether its oldest member has a surviving owner.
    let mut index = 0;
    while let Some(record) = saved.get(index) {
        let cycle = &record.cycle;
        if cycle.usage.quota_used_percent != Some(0.)
            || record.exhausted_at.is_some()
            || !timeline
                .idle_resets
                .contains(&cycle.scheduled_reset_at.timestamp_millis())
        {
            index += 1;
            continue;
        }
        let (start, end) = (cycle.started_at, cycle.ended_at);
        let recovered = corrected_recovery(record);
        if let Some(previous) = saved[index + 1..]
            .iter_mut()
            .find(|r| r.cycle.ended_at == Some(start))
        {
            let original = &mut previous.recovery;
            original.covered_until = original
                .covered_until
                .min(start - chrono::Duration::nanoseconds(1));
            if recovered.baseline_tokens > 0 {
                let mut covered_until = recovered.covered_until;
                if let Some(stop) = end {
                    covered_until = covered_until.min(stop - chrono::Duration::nanoseconds(1));
                }
                original
                    .merged_balances
                    .push(crate::storage::RecoveryBalance {
                        started_at: start,
                        covered_until,
                        tokens: recovered.baseline_tokens,
                    });
            }
            original.merged_balances.extend(recovered.merged_balances);
            previous.cycle.ended_at = end;
        } else if recovered.baseline_tokens > 0 || !recovered.merged_balances.is_empty() {
            // No adjacent week has been established to own this balance yet.
            index += 1;
            continue;
        }
        db.execute(
            "DELETE FROM reset_cycle_usage WHERE provider_id='codex' AND identity_key=?1
             AND window_id=?2 AND cycle_key=?3",
            rusqlite::params![id, key, start.timestamp_millis()],
        )?;
        saved.remove(index);
    }
    Ok(())
}

pub(super) fn build(
    db: &Connection,
    id: &str,
    inputs: &Inputs<'_>,
    api: &ModelPricing,
    credits: &ModelPricing,
) -> Result<UsageHistory, StorageError> {
    let load = |key| {
        if id.is_empty() {
            Ok(Vec::new())
        } else {
            Storage::reset_cycles_on(db, "codex", id, key)
        }
    };
    let mut api_saved = load(cycle_storage_key(false))?;
    let mut credit_saved = load(cycle_storage_key(true))?;
    remove_idle_cycles(
        db,
        id,
        cycle_storage_key(false),
        &mut api_saved,
        inputs.timeline,
    )?;
    remove_idle_cycles(
        db,
        id,
        cycle_storage_key(true),
        &mut credit_saved,
        inputs.timeline,
    )?;
    // Legacy rows attest to boundaries and a minimum token balance, not a
    // credit charge. Keep the original key and never import a dollar limit.
    for old in load("weekly")? {
        if !api_saved.iter().any(|r| same_week(r, &old)) {
            api_saved.push(old);
        }
    }
    // A derived cutoff is revisable; only a pre-journal cutoff has its own
    // independent provenance. Never let a rejected logged 100% survive by
    // taking the minimum with yesterday's materialized copy.
    let mut legacy = db
        .prepare("SELECT reset_ms,cutoff_ms FROM quota_legacy_cutoff WHERE identity_key=?1")?
        .query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    for row in api_saved.iter().chain(&credit_saved) {
        let reset = row.cycle.scheduled_reset_at.timestamp_millis();
        if let Some(at) = row
            .exhausted_at
            .map(|at| at.timestamp_millis())
            .filter(|&at| {
                row.cycle.usage.subscription_estimate.is_none()
                    && legacy.get(&reset).is_none_or(|&old| at < old)
            })
        {
            db.execute("INSERT INTO quota_legacy_cutoff VALUES(?1,?2,?3) ON CONFLICT(identity_key,reset_ms)
                        DO UPDATE SET cutoff_ms=min(cutoff_ms,excluded.cutoff_ms)",
                        rusqlite::params![id,reset,at])?;
            legacy.insert(reset, at);
        }
    }
    for row in api_saved.iter_mut().chain(&mut credit_saved) {
        let reset = row.cycle.scheduled_reset_at.timestamp_millis();
        if inputs.timeline.estimates.contains_key(&reset) && row.exhausted_at.is_some() {
            row.exhausted_at = legacy
                .get(&reset)
                .copied()
                .and_then(DateTime::from_timestamp_millis);
        }
    }
    // The two sealed prefixes have already been reconciled and priced
    // together. Never discharge their recovery balances with a suffix scan.
    let split = |saved: Vec<StoredResetCycle>| {
        saved.into_iter().partition::<Vec<_>, _>(|r| {
            inputs
                .omp
                .replay_from
                .is_some_and(|cut| r.cycle.ended_at.is_some_and(|end| end <= cut))
        })
    };
    let (mut past_api, mut api_saved) = split(api_saved);
    let (mut past_credit, mut credit_saved) = split(credit_saved);
    for record in &mut api_saved {
        if let Some(other) = credit_saved.iter_mut().find(|r| same_week(r, record)) {
            let cutoff = record
                .exhausted_at
                .into_iter()
                .chain(other.exhausted_at)
                .min();
            record.exhausted_at = cutoff;
            other.exhausted_at = cutoff;
        } else {
            credit_saved.push(record.clone());
        }
    }
    for record in &credit_saved {
        if !api_saved.iter().any(|r| same_week(r, record)) {
            api_saved.push(record.clone());
        }
    }
    // Large OMP histories are priced twice. Both passes read the same
    // immutable facts; keep all database reads and writes on this thread.
    let api_pass = || scan_usage_basis(inputs, api, &api_saved);
    let credit_pass = || scan_usage_basis(inputs, credits, &credit_saved);
    let ((mut dollars, mut api_cycles), (mut credit, mut credit_cycles)) =
        if inputs.omp.evidence.activity.len() >= 4096 {
            std::thread::scope(|scope| {
                let pending = scope.spawn(api_pass);
                let priced = credit_pass();
                (pending.join().expect("API pricing thread panicked"), priced)
            })
        } else {
            (api_pass(), credit_pass())
        };
    let current = inputs.timeline.current_reset;
    for record in &mut credit_cycles {
        let period = &mut record.cycle.usage;
        period.estimated_limit_usd = None;
        if period.subscription_estimate.is_none() {
            let cutoff = record
                .exhausted_at
                .or(record.cycle.ended_at)
                .unwrap_or(inputs.now);
            period.subscription_estimate = Some(observations::project(
                period.estimated_cost_usd,
                period.quota_used_percent,
                period.estimate_complete,
                None,
                cutoff.timestamp_millis(),
                record.recovery.boundary_conflict,
                None,
            ));
        }
        if let Some(peer) = api_cycles.iter_mut().find(|r| same_week(r, record)) {
            let raw = &mut peer.cycle.usage;
            raw.estimated_limit_usd = None;
            let estimate = &mut record.cycle.usage.subscription_estimate;
            if peer.cycle.ended_at != record.cycle.ended_at
                || peer.exhausted_at != record.exhausted_at
                || peer.recovery.boundary_conflict
            {
                *estimate = Some(observations::project(
                    record.cycle.usage.estimated_cost_usd,
                    record.cycle.usage.quota_used_percent,
                    record.cycle.usage.estimate_complete,
                    None,
                    inputs.now.timestamp_millis(),
                    true,
                    None,
                ));
            }
            raw.subscription_estimate.clone_from(estimate);
        }
    }
    observations::project_history(
        db,
        id,
        inputs.now,
        &legacy,
        inputs.timeline,
        credit_cycles.iter_mut().chain(&mut past_credit),
    )?;
    for (peers, sources) in [
        (&mut api_cycles, &credit_cycles),
        (&mut past_api, &past_credit),
    ] {
        for peer in peers.iter_mut() {
            if let Some(source) = sources.iter().find(|r| same_week(r, peer)) {
                peer.cycle
                    .usage
                    .subscription_estimate
                    .clone_from(&source.cycle.usage.subscription_estimate);
            }
        }
    }
    for (history, cycles) in [(&mut dollars, &api_cycles), (&mut credit, &credit_cycles)] {
        if let Some(period) = &mut history.weekly_cycle {
            period.estimated_limit_usd = None;
            period.subscription_estimate = cycles
                .iter()
                .find(|r| {
                    Some(r.cycle.scheduled_reset_at.timestamp_millis()) == current
                        && r.cycle.ended_at.is_none_or(|end| inputs.now < end)
                })
                .and_then(|r| r.cycle.usage.subscription_estimate.clone());
        }
    }
    let mut credit = finish(db, id, true, credit, credit_cycles)?;
    let mut dollars = finish(db, id, false, dollars, api_cycles)?;
    credit
        .weekly_cycles
        .extend(past_credit.into_iter().map(|r| r.cycle));
    dollars
        .weekly_cycles
        .extend(past_api.into_iter().map(|r| r.cycle));
    dollars.credit_usage = Some(Box::new(credit));
    Ok(dollars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::codex::observations::{Evidence, Point, Scan};
    use serde_json::json;

    fn weekly_quota(live: Point) -> QuotaWindow {
        QuotaWindow {
            id: "weekly".into(),
            label: "Weekly".into(),
            used_percent: live.percent,
            resets_at: DateTime::from_timestamp_millis(live.reset_ms),
            period_seconds: 604800,
            format: Default::default(),
            used_value: None,
            limit_value: None,
            unit: None,
            estimated: false,
            source_note: None,
        }
    }

    #[test]
    fn same_bucket_resets_and_independent_long_context_costs_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let reset = start + 604_800_000;
        let mut evidence = Evidence {
            complete: true,
            ..Default::default()
        };
        let mut events = Vec::new();
        for (offset, at, percent) in [
            (0, 0, 0.),
            (0, 15000, 5.),
            (30000, 31000, 0.),
            (30000, 46000, 5.),
        ] {
            let db = Storage::open(&path).unwrap();
            let now = DateTime::from_timestamp_millis(start + at).unwrap();
            let live = Point {
                at_ms: start + at,
                reset_ms: reset + offset,
                percent,
            };
            let quotas = [weekly_quota(live)];
            if percent > 0. {
                let n = if offset == 0 { 272000 } else { 272001 };
                let line = json!({"type":"event_msg","timestamp":now,"payload":{"type":"token_count",
                    "model":"gpt-6.3-astra","info":{"last_token_usage":{"input_tokens":n,"output_tokens":10000,"total_tokens":n+10000,
                    "input_tokens_details":{"cached_tokens":n-220000,"cache_write_tokens":120000,
                        "cache_write_tokens_details":{"ttl_30m_tokens":60000,"ttl_12h_tokens":60000}}}}}});
                events.extend(parse_jsonl(&line.to_string()));
                evidence.activity.push((start + at, start + at));
            }
            let usage = db
                .codex_refresh(|conn| {
                    let timeline = observations::observe(
                        conn,
                        "a",
                        Scan {
                            now: start + at,
                            live: &[live],
                            codex: &evidence,
                            omp: &evidence,
                            pi: &Evidence {
                                complete: true,
                                ..Default::default()
                            },
                        },
                    )?;
                    build(
                        conn,
                        "a",
                        &Inputs {
                            now,
                            quotas: &quotas,
                            events: &events,
                            omp: &Default::default(),
                            pi: &Default::default(),
                            timeline: &timeline,
                        },
                        &api,
                        &credits,
                    )
                })
                .unwrap();
            if percent > 0. {
                let raw = usage.weekly_cycle.as_ref().unwrap();
                let priced = usage
                    .credit_usage
                    .as_ref()
                    .unwrap()
                    .weekly_cycle
                    .as_ref()
                    .unwrap();
                let estimate = raw.subscription_estimate.as_ref().unwrap();
                assert_eq!(raw, &usage.weekly_cycles[0].usage);
                assert_eq!(raw.subscription_estimate, priced.subscription_estimate);
                assert_eq!(raw.estimated_limit_usd, None);
                let (list, equivalent) = if offset == 0 {
                    (3.0208, 2.1808)
                } else {
                    (5.8416008, 2.1808004)
                };
                assert!((raw.estimated_cost_usd.unwrap() - list).abs() < 1e-8);
                assert!((estimate.local_credits.unwrap() - equivalent * 25.).abs() < 1e-8);
                assert!((estimate.weekly_credits.unwrap() - equivalent * 500.).abs() < 1e-8);
                assert_eq!(estimate.shared_used_percent, Some(5.));
            }
        }
        let db = Storage::open(&path).unwrap();
        for basis in [true, false] {
            let days = db
                .load_reset_cycles("codex", "a", cycle_storage_key(basis))
                .unwrap();
            assert_eq!(days.len(), 2);
            assert_eq!(days[1].cycle.ended_at, Some(days[0].cycle.started_at));
            assert_eq!(
                (days[1].cycle.usage.tokens, days[0].cycle.usage.tokens),
                (282000, 282001)
            );
        }
    }

    #[test]
    fn discredited_auxiliary_cutoff_reprices_after_restart_without_unfreezing_quota() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.db");
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let reset = start + 604_800_000;
        let point = |ms, percent| Point {
            at_ms: start + ms,
            reset_ms: reset,
            percent,
        };
        let events=[10000,25000].into_iter().flat_map(|dt|{
            parse_jsonl(&json!({"type":"event_msg","timestamp":DateTime::from_timestamp_millis(start+dt).unwrap(),
             "payload":{"type":"token_count","model":"gpt-6-astra","info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}).to_string())
        }).collect::<Vec<_>>();
        let mut evidence = Evidence {
            complete: true,
            ..Default::default()
        };
        for (dt, p) in [
            (0, 0.),
            (15000, 6.),
            (30000, 100.),
            (45000, 100.),
            (60000, 100.),
        ] {
            if dt == 15000 {
                evidence.activity.push((start + 10000, start + 10000));
            }
            if dt == 30000 {
                evidence.activity.push((start + 25000, start + 25000));
                evidence.points.push(point(20000, 100.));
            }
            if dt == 45000 {
                evidence.points.push(point(20000, 6.));
            }
            let storage = Storage::open(&path).unwrap();
            let now = DateTime::from_timestamp_millis(start + dt).unwrap();
            let quota = weekly_quota(point(dt, p));
            let usage = storage
                .codex_refresh(|db| {
                    let ok = Evidence {
                        complete: true,
                        ..Default::default()
                    };
                    let timeline = observations::observe(
                        db,
                        "a",
                        Scan {
                            now: start + dt,
                            live: &[point(dt, p)],
                            codex: &evidence,
                            omp: &ok,
                            pi: &ok,
                        },
                    )?;
                    build(
                        db,
                        "a",
                        &Inputs {
                            now,
                            quotas: &[quota],
                            events: &events,
                            omp: &Default::default(),
                            pi: &Default::default(),
                            timeline: &timeline,
                        },
                        &api,
                        &credits,
                    )
                })
                .unwrap();
            if dt >= 30000 {
                for (history, price) in [
                    (&usage, &api),
                    (usage.credit_usage.as_deref().unwrap(), &credits),
                ] {
                    let row = history.weekly_cycle.as_ref().unwrap();
                    let estimate = row.subscription_estimate.as_ref().unwrap();
                    let n = if dt == 30000 { 1. } else { 2. };
                    assert_eq!(row.tokens, 220);
                    assert_eq!(
                        row.estimated_cost_usd,
                        Some(estimate_cost(&events[0], price).unwrap() * n)
                    );
                    if dt == 30000 {
                        assert!(!estimate.coverage_complete && estimate.reference);
                    } else {
                        assert_eq!(estimate.weekly_credits, None);
                    }
                    assert_eq!(
                        estimate.cutoff_ms,
                        start + if dt == 30000 { 20000 } else { 30000 }
                    );
                }
            }
        }
    }

    #[test]
    fn sealed_quota_and_silent_jump_revise_after_late_pi_and_image_without_touching_other_week() {
        replay_sealed_weeks(Late::PiThenImage);
    }

    #[test]
    fn late_omp_turn_revises_only_the_affected_weeks_on_change_removal_and_reopen() {
        replay_sealed_weeks(Late::Pending);
    }

    #[test]
    fn late_response_contradicting_a_repaired_request_revokes_only_its_weeks_limit() {
        replay_sealed_weeks(Late::Contradiction);
    }

    #[test]
    fn dated_damage_revokes_strict_sealed_coverage_even_after_deletion_and_restart() {
        replay_sealed_weeks(Late::Damage);
    }

    enum Late {
        PiThenImage,
        Pending,
        Contradiction,
        Damage,
    }

    fn omp_message(start: i64, user: &str, input: u64, tier: &str, complete: bool) -> String {
        let header = json!({"type":"session","id":"original"});
        let question = json!({"type":"message","id":user,"timestamp":start,
            "message":{"role":"user","provider":"openai-codex"}});
        let mut rows = format!("{header}\n{question}\n");
        if complete {
            let answer = json!({"type":"message","id":"answer","parentId":user,"timestamp":start+3000,
                "message":{"role":"assistant","provider":"openai-codex","model":"gpt-6-astra","responseId":"shared",
                 "serviceTier":tier,"usage":{"input":input,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":input}}});
            rows.push_str(&answer.to_string());
            rows.push('\n');
        }
        rows
    }

    fn omp_home(home: &Path) -> PathBuf {
        let sessions = home.join("agent/sessions");
        fs::create_dir_all(&sessions).unwrap();
        Connection::open(home.join("agent/agent.db")).unwrap().execute_batch(
          r#"CREATE TABLE auth_credentials(provider,credential_type,disabled_cause,updated_at,data);
             INSERT INTO auth_credentials VALUES('openai-codex','oauth',NULL,1,'{"accountId":"owner"}');"#).unwrap();
        sessions
    }

    fn omp_week_poll<'a>(
        home: &'a Path,
        api: &'a ModelPricing,
        credits: &'a ModelPricing,
        start: i64,
    ) -> impl Fn(&Storage, i64, f64) -> UsageHistory + 'a {
        move |storage, dt, p| {
            let now = DateTime::from_timestamp_millis(start + dt).unwrap();
            let live = Point {
                at_ms: start + dt,
                reset_ms: start + 604800000,
                percent: p,
            };
            let omp = omp_usage::retain_home(storage, home, now, Some("owner"), None).unwrap();
            let idle = Evidence {
                complete: true,
                ..Default::default()
            };
            storage
                .codex_refresh(|conn| {
                    let timeline = observations::observe(
                        conn,
                        "one",
                        Scan {
                            now: live.at_ms,
                            live: &[live],
                            codex: &idle,
                            omp: &omp.evidence,
                            pi: &idle,
                        },
                    )?;
                    build(
                        conn,
                        "one",
                        &Inputs {
                            now,
                            quotas: &[],
                            events: &[],
                            omp: &omp,
                            pi: &Default::default(),
                            timeline: &timeline,
                        },
                        api,
                        credits,
                    )
                })
                .unwrap()
        }
    }

    fn job_widget(start: i64, model: &str, counter: u64, explicit: bool) -> Value {
        let cost = if model == "gpt-6.2-astra" {
            json!({"input":2.4,"output":0.04,"cacheRead":0.004,"cacheWrite":0,"total":2.444})
        } else {
            json!({"input":0.3,"output":0.1,"cacheRead":0.01,"cacheWrite":0,"total":0.41})
        };
        let mut row = json!({"type":"model_usage","id":"job","purpose":"job-widget",
            "timestamp":start+9000,"provider":"openai-codex","model":model,
            "api":"openai-codex-responses","stopReason":"toolUse",
            "usage":{"input":300000,"output":1000,"cacheRead":10000,"cacheWrite":0,
            "totalTokens":311000,"premiumRequests":counter,"cost":cost}});
        if explicit {
            row["serviceTier"] = json!("standard");
        }
        row
    }

    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];

    #[track_caller]
    fn check_widget(history: UsageHistory, complete: bool) {
        for (basis, price) in [
            (&history, 4.868),
            (history.credit_usage.as_deref().unwrap(), 2.444),
        ] {
            let cycle = &basis.weekly_cycles[0];
            assert_eq!(
                cycle.model_usage.as_ref().unwrap()[0].request_count,
                Some(1)
            );
            let period = &cycle.usage;
            let s = period.subscription_estimate.as_ref().unwrap();
            assert_eq!(period.tokens, 311000);
            assert_eq!(period.estimate_complete, complete);
            assert_eq!(s.pricing_complete, complete);
            if complete {
                assert!((period.estimated_cost_usd.unwrap() - price).abs() < 1e-10);
                assert!((s.weekly_credits.unwrap() - 61.1 * 100. / 6.).abs() < 1e-8);
            } else {
                assert_eq!(period.estimated_cost_usd, None);
                assert_eq!(s.weekly_credits, None);
            }
        }
    }

    #[test]
    fn strongest_speed_proof_resolves_only_weaker_disputes_in_every_snapshot_order() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let header = json!({"type":"session","id":"original"});
        let job = |counter, explicit| job_widget(start, "gpt-6.3-astra", counter, explicit);
        let mut fast = job(1, true);
        fast["serviceTier"] = json!("priority");
        let mut metering = job(1, false);
        metering["usage"]["input"] = json!(299999);
        metering["usage"]["output"] = json!(1001);
        let mut purpose = job(1, false);
        purpose["purpose"] = json!("memory");
        let mut time = job(1, false);
        time["timestamp"] = json!(start + 9001);
        for (other, complete) in [
            (job(1, false), true),
            (fast, false),
            (metering, false),
            (purpose, false),
            (time, false),
        ] {
            let mut rows = [job(0, false), other, job(0, true)];
            // Only a shared response ID proves identity across timestamps.
            if rows[0]["timestamp"] != rows[1]["timestamp"] {
                for row in &mut rows {
                    row["responseId"] = json!("same-job");
                }
            }
            for order in ORDERS {
                for separate in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let home = dir.path().join("omp");
                    let sessions = omp_home(&home);
                    let path = dir.path().join("ledger.db");
                    let poll = omp_week_poll(&home, &api, &credits, start);
                    let store = Storage::open(&path).unwrap();
                    poll(&store, 0, 0.);
                    let [a, b, c] = order.map(|index| &rows[index]);
                    if separate {
                        for (name, row) in [("a", a), ("b", b), ("c", c)] {
                            fs::write(
                                sessions.join(format!("{name}.jsonl")),
                                format!("{header}\n{row}\n"),
                            )
                            .unwrap();
                        }
                    } else {
                        fs::write(
                            sessions.join("all.jsonl"),
                            format!("{header}\n{a}\n{b}\n{c}\n"),
                        )
                        .unwrap();
                    }
                    check_widget(poll(&store, 15000, 6.), complete);
                    check_widget(poll(&store, 30000, 6.), complete);
                    drop(store);
                    fs::remove_dir_all(&sessions).unwrap();
                    check_widget(poll(&Storage::open(&path).unwrap(), 45000, 6.), complete);
                }
            }
        }
    }

    #[test]
    fn late_explicit_tier_releases_only_an_inference_dispute_across_refreshes() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let header = json!({"type":"session","id":"original"});
        let job = |counter, explicit| job_widget(start, "gpt-6.3-astra", counter, explicit);
        for hard in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("omp");
            let sessions = omp_home(&home);
            let path = dir.path().join("ledger.db");
            let poll = omp_week_poll(&home, &api, &credits, start);
            let store = Storage::open(&path).unwrap();
            poll(&store, 0, 0.);
            let mut second = job(1, hard);
            if hard {
                second["serviceTier"] = json!("priority");
            }
            fs::write(
                sessions.join("a.jsonl"),
                format!("{header}\n{}\n{second}\n", job(0, hard)),
            )
            .unwrap();
            check_widget(poll(&store, 15000, 6.), false);
            drop(store);
            let store = Storage::open(&path).unwrap();
            fs::write(
                sessions.join("b.jsonl"),
                format!("{header}\n{}\n", job(0, true)),
            )
            .unwrap();
            check_widget(poll(&store, 30000, 6.), !hard);
            check_widget(poll(&store, 45000, 6.), !hard);
            drop(store);
            fs::remove_dir_all(&sessions).unwrap();
            check_widget(poll(&Storage::open(&path).unwrap(), 60000, 6.), !hard);
        }
    }

    #[test]
    fn two_disputed_forks_cannot_taint_an_original_in_any_arrival_order() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let original = job_widget(start, "gpt-6.3-astra", 0, true);
        let mut changed = original.clone();
        changed["usage"]["input"] = json!(299999);
        changed["usage"]["output"] = json!(1001);
        let fork = |id: &str| json!({"type":"session","id":id,"parentSession":"original","timestamp":start+10000});
        let copies = [
            (json!({"type":"session","id":"original"}), &original),
            (fork("fork-a"), &original),
            (fork("fork-b"), &changed),
        ];
        for order in ORDERS {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("omp");
            let sessions = omp_home(&home);
            let path = dir.path().join("ledger.db");
            let poll = omp_week_poll(&home, &api, &credits, start);
            let store = Storage::open(&path).unwrap();
            poll(&store, 0, 0.);
            for (index, copy) in order.into_iter().enumerate() {
                let (header, row) = &copies[copy];
                fs::write(
                    sessions.join(format!("{index}.jsonl")),
                    format!("{header}\n{row}\n"),
                )
                .unwrap();
                let history = poll(&store, (index as i64 + 1) * 15000, 6.);
                if index > 0 {
                    check_widget(history, order[..=index].contains(&0));
                }
            }
            drop(store);
            fs::remove_dir_all(&sessions).unwrap();
            check_widget(poll(&Storage::open(&path).unwrap(), 60000, 6.), true);
        }
    }

    #[test]
    fn duplicate_omp_fields_cannot_certify_a_bill_by_key_order() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let header = json!({"type":"session","id":"original"});
        for (explicit, key, other, complete) in [
            (true, r#""input":300000"#, r#""input":1"#, false),
            (
                true,
                r#""serviceTier":"standard""#,
                r#""serviceTier":"priority""#,
                false,
            ),
            (
                false,
                r#""premiumRequests":0"#,
                r#""premiumRequests":1"#,
                false,
            ),
            (true, r#""input":300000"#, r#""input":300000"#, true),
        ] {
            let job = job_widget(start, "gpt-6.3-astra", 0, explicit).to_string();
            for pair in [format!("{key},{other}"), format!("{other},{key}")] {
                let row = job.replacen(key, &pair, 1);
                assert_ne!(row, job);
                let dir = tempfile::tempdir().unwrap();
                let home = dir.path().join("omp");
                let file = omp_home(&home).join("job.jsonl");
                let path = dir.path().join("ledger.db");
                let poll = omp_week_poll(&home, &api, &credits, start);
                let store = Storage::open(&path).unwrap();
                poll(&store, 0, 0.);
                fs::write(&file, format!("{header}\n{row}\n")).unwrap();
                check_widget(poll(&store, 15000, 6.), complete);
                check_widget(poll(&store, 30000, 6.), complete);
                drop(store);
                fs::remove_file(file).unwrap();
                check_widget(poll(&Storage::open(&path).unwrap(), 45000, 6.), complete);
            }
        }
    }

    #[test]
    fn conflicting_premium_counters_cannot_be_priced_from_the_other_copy() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        for model in ["gpt-6.2-astra", "gpt-6.3-astra"] {
            let job = |counter, explicit| {
                let header = json!({"type":"session","id":"original"});
                let row = job_widget(start, model, counter, explicit);
                format!("{header}\n{row}\n")
            };
            for reverse in [false, true] {
                for explicit in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let home = dir.path().join("omp");
                    let sessions = omp_home(&home);
                    let path = dir.path().join("ledger.db");
                    let poll = omp_week_poll(&home, &api, &credits, start);
                    let store = Storage::open(&path).unwrap();
                    poll(&store, 0, 0.);
                    let (left, right) = if reverse {
                        ("z.jsonl", "a.jsonl")
                    } else {
                        ("a.jsonl", "z.jsonl")
                    };
                    fs::write(sessions.join(left), job(0, false)).unwrap();
                    fs::write(sessions.join(right), job(1, explicit)).unwrap();
                    let check = |history: UsageHistory| {
                        for basis in [&history, history.credit_usage.as_deref().unwrap()] {
                            let period = &basis.weekly_cycles[0].usage;
                            let s = period.subscription_estimate.as_ref().unwrap();
                            assert_eq!(period.tokens, 311000);
                            assert_eq!(period.estimate_complete, explicit, "{model}");
                            assert_eq!(s.pricing_complete, explicit);
                            assert_eq!(s.weekly_credits.is_some(), explicit);
                            assert_eq!(period.estimated_cost_usd.is_some(), explicit);
                        }
                    };
                    check(poll(&store, 15000, 6.));
                    check(poll(&store, 30000, 6.));
                    drop(store);
                    fs::remove_dir_all(&sessions).unwrap();
                    check(poll(&Storage::open(&path).unwrap(), 45000, 6.));
                }
            }
            // A real correction in one source does not create competing copies.
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("omp");
            let file = omp_home(&home).join("single.jsonl");
            let poll = omp_week_poll(&home, &api, &credits, start);
            let store = Storage::open(&dir.path().join("ledger.db")).unwrap();
            poll(&store, 0, 0.);
            for (t, counter) in [(15000, 1), (30000, 0)] {
                fs::write(&file, job(counter, false)).unwrap();
                let history = poll(&store, t, 6.);
                let estimate = history.weekly_cycles[0]
                    .usage
                    .subscription_estimate
                    .as_ref()
                    .unwrap();
                assert_eq!(estimate.weekly_credits.is_some(), counter == 0);
            }
        }
    }

    #[test]
    fn a_malformed_amount_cannot_certify_its_own_fallback_total() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("omp");
        let file = omp_home(&home).join("partial.jsonl");
        let db = dir.path().join("ledger.db");
        let poll = omp_week_poll(&home, &api, &credits, start);
        let store = Storage::open(&db).unwrap();
        poll(&store, 0, 0.);
        let header = json!({"type":"session","id":"original"});
        let row = json!({"type":"message","id":"invalid","timestamp":start+5000,"message":{
            "role":"assistant","provider":"openai-codex","model":"gpt-6-astra","serviceTier":"standard",
            "usage":{"input":"100000","output":10000,"cacheRead":0,"cacheWrite":0}}});
        fs::write(&file, format!("{header}\n{row}\n")).unwrap();
        let check = |usage: UsageHistory| {
            for history in [&usage, usage.credit_usage.as_deref().unwrap()] {
                let period = &history.weekly_cycles[0].usage;
                let s = period.subscription_estimate.as_ref().unwrap();
                assert_eq!(period.tokens, 10000);
                assert_eq!(period.estimated_cost_usd, None);
                assert!(!period.estimate_complete && !s.pricing_complete);
                assert_eq!(s.weekly_credits, None);
            }
        };
        check(poll(&store, 15000, 6.));
        check(poll(&store, 30000, 6.));
        drop(store);
        fs::remove_file(file).unwrap();
        check(poll(&Storage::open(&db).unwrap(), 45000, 6.));
    }

    #[test]
    fn competing_same_session_bills_do_not_project_a_weekly_limit_in_either_price_basis() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        enum Copies {
            Files,
            ConflictingTier,
            EntryRows,
        }
        for (other, tier, copies) in [
            (200000, "standard", Copies::Files),
            (100000, "priority", Copies::Files),
            (100000, "priority", Copies::ConflictingTier),
            (200000, "standard", Copies::EntryRows),
        ] {
            for reverse in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let home = dir.path().join("omp");
                let sessions = omp_home(&home);
                let db = dir.path().join("history.db");
                let poll = omp_week_poll(&home, &api, &credits, start);
                let store = Storage::open(&db).unwrap();
                poll(&store, 0, 0.);
                let original = omp_message(start + 5000, "u", 100000, "standard", true);
                let alternate = omp_message(start + 5000, "u", other, tier, true);
                let (a, b) = if reverse {
                    ("z.jsonl", "a.jsonl")
                } else {
                    ("a.jsonl", "z.jsonl")
                };
                match copies {
                    Copies::EntryRows => {
                        let row = |rows: &str| {
                            let mut row: Value =
                                serde_json::from_str(rows.lines().next_back().unwrap()).unwrap();
                            row.as_object_mut().unwrap().remove("parentId");
                            row["message"].as_object_mut().unwrap().remove("responseId");
                            row
                        };
                        let mut rows = [row(&original), row(&alternate)];
                        if reverse {
                            rows.reverse();
                        }
                        fs::write(
                            sessions.join("single.jsonl"),
                            format!(
                                "{}\n{}\n{}\n",
                                original.lines().next().unwrap(),
                                rows[0],
                                rows[1]
                            ),
                        )
                        .unwrap();
                    }
                    Copies::Files | Copies::ConflictingTier => {
                        fs::write(sessions.join(a), original).unwrap();
                        let mut lines = alternate.lines();
                        let header = lines.next().unwrap();
                        let user = lines.next().unwrap();
                        let mut answer: Value =
                            serde_json::from_str(lines.next().unwrap()).unwrap();
                        if matches!(copies, Copies::ConflictingTier) {
                            answer["message"]["service_tier"] = json!("default");
                        }
                        fs::write(sessions.join(b), format!("{header}\n{user}\n{answer}\n"))
                            .unwrap();
                    }
                }
                let check = |usage: UsageHistory| {
                    for history in [&usage, usage.credit_usage.as_deref().unwrap()] {
                        let cycle = &history.weekly_cycles[0];
                        let estimate = cycle.usage.subscription_estimate.as_ref().unwrap();
                        assert!(!cycle.usage.estimate_complete);
                        assert!(!estimate.pricing_complete);
                        assert_eq!(estimate.weekly_credits, None);
                        assert_eq!(
                            cycle.model_usage.as_ref().unwrap()[0].request_count,
                            Some(1)
                        );
                        assert_eq!(cycle.usage.tokens, other);
                        assert_eq!(estimate.suspected_external_pp, None);
                    }
                };
                check(poll(&store, 15000, 6.));
                check(poll(&store, 30000, 6.));
                drop(store);
                fs::remove_dir_all(&sessions).unwrap();
                check(poll(&Storage::open(&db).unwrap(), 45000, 6.));
            }
        }
    }

    const HISTORY_START: i64 = 1_800_000_000_000;
    const HISTORY_WEEK: i64 = 604_800_000;

    fn history_at(ms: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(HISTORY_START + ms).unwrap()
    }

    fn history_sample(start: i64, at: i64, percent: f64) -> Point {
        Point {
            at_ms: HISTORY_START + at,
            reset_ms: HISTORY_START + start + HISTORY_WEEK,
            percent,
        }
    }

    fn history_bill(at: i64, model: &str) -> TokenEvent {
        parse_jsonl(
            &json!({
                "type":"event_msg","timestamp":history_at(at),
                "payload":{"type":"token_count","model":model,"service_tier":"standard",
                    "info":{"last_token_usage":{"input_tokens":300000,"output_tokens":10000,
                        "total_tokens":310000}}}
            })
            .to_string(),
        )
        .remove(0)
    }

    fn cached_bill(at: i64, model: &str) -> TokenEvent {
        parse_jsonl(
            &json!({
                "type":"event_msg","timestamp":history_at(at),
                "payload":{"type":"token_count","model":model,"service_tier":"standard",
                    "info":{"last_token_usage":{"input_tokens":100,"cached_input_tokens":25,
                        "output_tokens":10,"total_tokens":110}}}
            })
            .to_string(),
        )
        .remove(0)
    }

    #[test]
    fn weekly_cache_matches_daily_for_priced_and_unpriced_native_and_omp_requests() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("omp");
        let sessions = omp_home(&home);
        let header = json!({"type":"session","id":"original"});
        let mut rows = format!("{header}\n");
        let mut events = Vec::new();
        for (at, model) in [(1_000, "gpt-6-astra"), (2_000, "unlisted-model")] {
            events.push(cached_bill(at, model));
            let row = json!({"type":"message","id":model,"timestamp":HISTORY_START+at,
                "message":{"role":"assistant","provider":"openai-codex","model":model,
                    "serviceTier":"standard","usage":{"input":30,"output":5,
                        "cacheRead":50,"cacheWrite":20,"totalTokens":105}}});
            rows.push_str(&row.to_string());
            rows.push('\n');
        }
        fs::write(sessions.join("usage.jsonl"), rows).unwrap();
        let store = Storage::open(&dir.path().join("usage.db")).unwrap();
        let now = history_at(5_000);
        let omp = omp_usage::retain_home(&store, &home, now, Some("owner"), None).unwrap();
        let live = history_sample(0, 5_000, 5.);
        let quotas = [weekly_quota(live)];
        let timeline = observations::Timeline {
            anchors: vec![current_weekly_anchor(&quotas, now).unwrap()],
            current_reset: Some(live.reset_ms),
            ..Default::default()
        };
        let inputs = Inputs {
            now,
            quotas: &quotas,
            events: &events,
            omp: &omp,
            pi: &Default::default(),
            timeline: &timeline,
        };
        let mut pricing = crate::pricing::test_bundled_pricing();
        for credits in [false, true] {
            pricing.codex_credit_mode = credits;
            let (history, cycles) = scan_usage_basis(&inputs, &pricing, &[]);
            let week = history.weekly_cycle.unwrap();
            assert_eq!(week, cycles[0].cycle.usage);
            assert_eq!(
                week.model_breakdown,
                history.last_30_days.unwrap().model_breakdown
            );
            assert!(!week.estimate_complete);
            let models = week.model_breakdown.unwrap().models;
            for (name, prefix, priced) in [
                ("gpt-6-astra", "", true),
                ("Other", "unlisted-model · ", false),
            ] {
                let model = models.iter().find(|m| m.model == name).unwrap();
                assert_eq!(
                    (model.cache_read_tokens, model.prompt_tokens),
                    (Some(75), Some(200))
                );
                let variants = model.variants.as_ref().unwrap();
                for (source, read) in [("Codex", 25), ("Oh My Pi", 50)] {
                    let label = format!("{prefix}{source}");
                    let variant = variants.iter().find(|v| v.model == label).unwrap();
                    assert_eq!(variant.cost_usd.is_some(), priced);
                    assert_eq!(
                        (variant.cache_read_tokens, variant.prompt_tokens),
                        (Some(read), Some(100))
                    );
                }
            }
        }
    }

    fn history_poll(
        store: &Storage,
        points: &[Point],
        events: &[TokenEvent],
        cut: Option<i64>,
    ) -> UsageHistory {
        history_refresh(store, points, events, cut, None)
    }

    fn history_refresh(
        store: &Storage,
        points: &[Point],
        events: &[TokenEvent],
        cut: Option<i64>,
        live: Option<Point>,
    ) -> UsageHistory {
        history_with_native(store, points, events, cut, live, &[])
    }

    fn history_with_native(
        store: &Storage,
        points: &[Point],
        events: &[TokenEvent],
        cut: Option<i64>,
        live: Option<Point>,
        native: &[Point],
    ) -> UsageHistory {
        let now = history_at(live.map_or(8 * HISTORY_WEEK, |p| p.at_ms - HISTORY_START));
        let quota = live.map(weekly_quota);
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let mut omp = omp_usage::OmpUsage::default();
        omp.owner = Some("one".into());
        omp.replay_from = cut.map(history_at);
        omp.evidence.points.extend_from_slice(points);
        let empty = Evidence::default();
        let codex = Evidence {
            points: native.to_vec(),
            ..Default::default()
        };
        store
            .codex_refresh(|db| {
                let timeline = observations::observe_from(
                    db,
                    "one",
                    Scan {
                        now: now.timestamp_millis(),
                        live: live.as_slice(),
                        codex: &codex,
                        omp: &omp.evidence,
                        pi: &empty,
                    },
                    omp.replay_from,
                )?;
                build(
                    db,
                    "one",
                    &Inputs {
                        now,
                        quotas: quota.as_slice(),
                        events,
                        omp: &omp,
                        pi: &Default::default(),
                        timeline: &timeline,
                    },
                    &api,
                    &credits,
                )
            })
            .unwrap()
    }

    #[test]
    fn rechecks_old_echo_verdict_and_revokes_it_on_a_second_return() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cycles.db");
        let store = Storage::open(&path).unwrap();
        let events = [
            history_bill(350_000, "gpt-6-astra"),
            history_bill(1_100_000, "gpt-6-astra"),
        ];
        let old = |at, p| history_sample(0, at, p);
        let new = |at, p| history_sample(900_000, at, p);
        let receipt = |store: &Storage, live: Point| {
            let empty = Evidence::default();
            store
                .codex_refresh(|db| {
                    observations::observe(
                        db,
                        "one",
                        Scan {
                            now: live.at_ms,
                            live: &[live],
                            codex: &empty,
                            omp: &empty,
                            pi: &empty,
                        },
                    )
                })
                .unwrap();
        };
        for live in [
            old(300_000, 60.),
            old(620_000, 76.),
            new(934_000, 0.),
            old(1_248_000, 76.),
        ] {
            receipt(&store, live);
        }
        let previous = |store: &Storage| {
            history_poll(store, &[new(957_000, 0.)], &events, None)
                .credit_usage
                .unwrap()
                .weekly_cycles[1]
                .usage
                .clone()
        };
        assert!(previous(&store).reference_limit_usd.is_none());
        receipt(&store, new(1_562_000, 21.));
        assert!(previous(&store).reference_limit_usd.is_some());
        store
            .codex_refresh(|db| {
                db.execute(
                    "UPDATE quota_history_checks SET valid=0,rules_version=2",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        drop(store);
        let store = Storage::open(&path).unwrap();
        let restored = previous(&store);
        // One 300k input + 10k output bill at 250 / 1,250 credits per million.
        assert_eq!(restored.reference_limit_usd, Some(3.5 * (100. / 76.)));
        assert_eq!(
            restored.subscription_estimate.unwrap().cutoff_ms,
            HISTORY_START + 620_000
        );
        // A late return outside the confirmation horizon must invalidate the
        // cached result even if its deadline is rounded one second differently.
        drop(store);
        let store = Storage::open(&path).unwrap();
        receipt(&store, history_sample(1_000, 2_000_000, 76.));
        assert!(previous(&store).reference_limit_usd.is_none());
        let fresh = Storage::open(&dir.path().join("changed.db")).unwrap();
        for live in [
            old(300_000, 60.),
            old(620_000, 76.),
            new(934_000, 0.),
            history_sample(1_000, 1_248_000, 77.),
            new(1_562_000, 21.),
        ] {
            receipt(&fresh, live);
        }
        for db in [&store, &fresh] {
            let usage = history_poll(db, &[new(957_000, 0.)], &events, None);
            let credit = usage.credit_usage.unwrap();
            assert_eq!(credit.weekly_cycles.len(), 2);
            for cycle in credit.weekly_cycles {
                assert!(cycle.usage.reference_limit_usd.is_none());
                let estimate = cycle.usage.subscription_estimate.unwrap();
                assert!(estimate.weekly_credits.is_none());
                assert_eq!(estimate.hidden_reason.as_deref(), Some("conflict"));
            }
        }
    }

    #[test]
    fn delayed_early_reset_closes_the_saved_week_and_reprices_both_sides_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cycles.db");
        let start = 93_965_000;
        let old = |dt| history_sample(0, start + dt, 85.);
        let new = |dt, p| history_sample(start, start + dt, p);
        // The second bill belongs to the old week, but is past its last reliable
        // wham cutoff. The bill exactly at the boundary belongs to the new week.
        let bills =
            [-120_000, -1, 0, 700_000, 1_300_000].map(|dt| history_bill(start + dt, "gpt-6-astra"));
        let store = Storage::open(&path).unwrap();
        history_refresh(&store, &[], &bills[..1], None, Some(old(-92_000)));
        for (omp, wham) in [(60_000, 222_000), (400_000, 542_000)] {
            history_refresh(&store, &[old(omp)], &bills[..3], None, Some(old(wham)));
        }
        for credit in [false, true] {
            let saved = store
                .load_reset_cycles("codex", "one", cycle_storage_key(credit))
                .unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].cycle.ended_at, None);
            assert_eq!(saved[0].cycle.usage.tokens, 930_000);
            assert!(saved[0].recovery.covered_until < history_at(start));
        }
        drop(store);

        let store = Storage::open(&path).unwrap();
        history_refresh(
            &store,
            &[new(672_000, 0.)],
            &bills[..4],
            None,
            Some(new(867_000, 1.)),
        );
        history_refresh(&store, &[], &bills[..4], None, Some(new(1_180_000, 3.)));
        let live = new(1_490_000, 5.);
        let check = |usage: UsageHistory| {
            let credit = usage.credit_usage.as_deref().unwrap();
            for (basis, cost) in [(&usage, 6.75), (credit, 3.5)] {
                assert_eq!(basis.weekly_cycles.len(), 2);
                let current = &basis.weekly_cycles[0];
                let previous = &basis.weekly_cycles[1];
                assert_eq!(previous.scheduled_reset_at, history_at(HISTORY_WEEK));
                assert_eq!(previous.ended_at, Some(history_at(start)));
                assert_eq!(previous.usage.tokens, 620_000);
                assert_eq!(previous.usage.estimated_cost_usd, Some(cost));
                assert_eq!(previous.usage.quota_used_percent, Some(85.));
                let past = previous.usage.subscription_estimate.as_ref().unwrap();
                assert_eq!(past.cutoff_ms, old(-92_000).at_ms);
                assert_eq!(past.local_credits, Some(87.5));
                assert_ne!(past.hidden_reason.as_deref(), Some("conflict"));
                assert_eq!(current.started_at, history_at(start));
                assert_eq!(current.scheduled_reset_at, history_at(start + HISTORY_WEEK));
                assert_eq!(current.ended_at, None);
                assert_eq!(basis.weekly_cycle.as_ref(), Some(&current.usage));
                assert_eq!(current.usage.tokens, 930_000);
                assert_eq!(current.usage.estimated_cost_usd, Some(3. * cost));
                assert_eq!(current.usage.quota_used_percent, Some(5.));
                let estimate = current.usage.subscription_estimate.as_ref().unwrap();
                assert_eq!(estimate.cutoff_ms, live.at_ms);
                assert_eq!(estimate.shared_used_percent, Some(5.));
                assert_eq!(estimate.local_credits, Some(262.5));
                assert_eq!(estimate.weekly_credits, Some(5_250.));
                assert_eq!(estimate.hidden_reason, None);
            }
            assert_eq!(usage.weekly_cycles[1].usage.reference_limit_usd, None);
            assert_eq!(
                credit.weekly_cycles[1].usage.reference_limit_usd,
                Some(3.5 * (100. / 85.))
            );
        };
        check(history_refresh(&store, &[], &bills, None, Some(live)));
        store
            .codex_refresh(|db| {
                assert_eq!(
                    db.execute(
                        "UPDATE quota_history_checks SET valid=0,rules_version=4",
                        [],
                    )?,
                    1
                );
                Ok(())
            })
            .unwrap();
        drop(store);

        // Only the new week's bills are replayed. Revalidate the sealed week's
        // old negative verdict from the journal, without a fresh receipt.
        let store = Storage::open(&path).unwrap();
        check(history_refresh(
            &store,
            &[],
            &bills[2..],
            Some(start),
            Some(live),
        ));
    }

    #[test]
    fn native_only_old_reset_jitter_on_either_side_of_the_first_omp_zero() {
        let bills = [500_000, 1_300_000].map(|at| history_bill(at, "gpt-6-astra"));
        let old = |at| history_sample(0, at, 85.);
        let new = |at, p| history_sample(900_000, at, p);
        for (last_wham, at, conflict, valid_history) in [
            // Native cache alone can veto the old reference, not the new week.
            (700_000, 1_499_000, false, false),
            (700_000, 1_510_000, false, false),
            // Once wham itself trails the boundary, validate the whole tail.
            (1_200_000, 1_499_000, false, true),
            (1_200_000, 1_510_000, true, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Storage::open(&dir.path().join("weeks.db")).unwrap();
            history_refresh(&store, &[], &bills[..1], None, Some(old(600_000)));
            history_refresh(&store, &[], &bills[..1], None, Some(old(last_wham)));
            history_with_native(
                &store,
                &[new(1_500_000, 0.)],
                &bills,
                None,
                Some(new(1_600_000, 1.)),
                &[history_sample(1_000, at, 85.)],
            );
            let h = history_refresh(&store, &[], &bills, None, Some(new(1_900_000, 5.)));
            let credits = h.credit_usage.as_ref().unwrap();
            assert_eq!(
                credits.weekly_cycles[1].usage.reference_limit_usd.is_some(),
                valid_history
            );
            for basis in [&h, credits] {
                assert_eq!(basis.weekly_cycles.len(), 2);
                for cycle in &basis.weekly_cycles {
                    let estimate = cycle.usage.subscription_estimate.as_ref().unwrap();
                    assert_eq!(
                        estimate.hidden_reason.as_deref() == Some("conflict"),
                        conflict
                    );
                }
                let current = basis.weekly_cycle.as_ref().unwrap();
                assert_eq!(
                    current
                        .subscription_estimate
                        .as_ref()
                        .unwrap()
                        .weekly_credits
                        .is_none(),
                    conflict
                );
            }
        }
    }

    #[test]
    fn resumed_cli_cache_before_wham_does_not_taint_a_later_exhausted_week() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weeks.db");
        let store = Storage::open(&path).unwrap();
        let new = |at, p| history_sample(9_000_000, at, p);
        let logs = [history_sample(0, 4_200_000, 63.), new(11_480_000, 0.)];
        let native = [history_sample(0, 14_275_000, 63.), new(14_289_000, 0.)];
        let bills = [2_000_000, 15_000_000, 65_000_000].map(|at| history_bill(at, "gpt-6-astra"));
        history_with_native(
            &store,
            &logs,
            &bills,
            None,
            Some(new(63_000_000, 29.)),
            &native,
        );
        drop(store);
        let store = Storage::open(&path).unwrap();
        let usage = history_refresh(&store, &[], &bills, None, Some(new(70_000_000, 100.)));
        let credit = usage.credit_usage.as_deref().unwrap();
        assert_eq!(credit.weekly_cycles[1].usage.reference_limit_usd, None);
        for basis in [&usage, credit] {
            let old = &basis.weekly_cycles[1].usage;
            assert_eq!(
                old.subscription_estimate
                    .as_ref()
                    .unwrap()
                    .hidden_reason
                    .as_deref(),
                Some("incompleteCoverage")
            );
            let current = basis.weekly_cycle.as_ref().unwrap();
            assert_eq!(current, &basis.weekly_cycles[0].usage);
            let estimate = current.subscription_estimate.as_ref().unwrap();
            assert!(estimate.reference);
            assert_eq!(estimate.weekly_credits, Some(175.));
            assert_eq!(estimate.hidden_reason, None);
        }
        // The same old generation *inside* wham's interval is a real overlap.
        let disputed = history_with_native(
            &store,
            &[],
            &bills,
            None,
            Some(new(71_000_000, 100.)),
            &[history_sample(0, 64_000_000, 63.)],
        );
        let estimate = disputed
            .weekly_cycle
            .unwrap()
            .subscription_estimate
            .unwrap();
        assert_eq!(estimate.hidden_reason.as_deref(), Some("conflict"));
        assert_eq!(estimate.weekly_credits, None);
    }

    #[test]
    fn first_wham_after_omp_confirmation_uses_the_persisted_split_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weeks.db");
        let store = Storage::open(&path).unwrap();
        let bills =
            [500_000, 900_500, 901_000, 1_700_000].map(|at| history_bill(at, "gpt-6-astra"));
        for at in [600_000, 1_200_000] {
            history_refresh(&store, &[], &bills, None, Some(history_sample(0, at, 85.)));
        }
        let logs = [
            history_sample(901_000, 1_500_000, 0.),
            history_sample(901_000, 1_600_000, 1.),
        ];
        let initial = history_poll(&store, &logs, &bills, None);
        assert_eq!(initial.weekly_cycles[1].ended_at, Some(history_at(901_000)));
        drop(store);
        for at in [1_900_000, 2_200_000] {
            let store = Storage::open(&path).unwrap();
            let h = history_refresh(
                &store,
                &[],
                &bills,
                None,
                Some(history_sample(900_000, at, 5.)),
            );
            for basis in [&h, h.credit_usage.as_deref().unwrap()] {
                assert_eq!(basis.weekly_cycles.len(), 2);
                let current = &basis.weekly_cycles[0];
                let previous = &basis.weekly_cycles[1];
                // Rounding must not reopen a closed boundary. The 900.5s
                // request stays on the old side, and the 901s one on the new.
                assert_eq!(previous.ended_at, Some(current.started_at));
                assert_eq!(current.started_at, history_at(901_000));
                assert_eq!(previous.usage.tokens, 620_000);
                assert_eq!(current.usage.tokens, 620_000);
                assert_eq!(basis.weekly_cycle.as_ref(), Some(&current.usage));
                let estimate = current.usage.subscription_estimate.as_ref().unwrap();
                assert_eq!(estimate.local_credits, Some(175.));
                assert_eq!(estimate.weekly_credits, Some(3_500.));
                assert_eq!(estimate.cutoff_ms, HISTORY_START + at);
            }
        }
    }

    #[test]
    fn rounded_later_wham_does_not_extend_the_previous_billing_cut() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weeks.db");
        let store = Storage::open(&path).unwrap();
        let bills = [500_000, 850_000, 900_000, 900_500, 1_700_000]
            .map(|at| history_bill(at, "gpt-6-astra"));
        for at in [600_000, 900_500, 1_200_000] {
            history_refresh(&store, &[], &bills, None, Some(history_sample(0, at, 85.)));
        }
        let logs = [
            history_sample(900_000, 1_500_000, 0.),
            history_sample(900_000, 1_600_000, 1.),
        ];
        history_poll(&store, &logs, &bills, None);
        drop(store);
        for at in [1_900_000, 2_200_000] {
            let store = Storage::open(&path).unwrap();
            let history = history_refresh(
                &store,
                &[],
                &bills,
                None,
                Some(history_sample(901_000, at, 5.)),
            );
            let credits = history.credit_usage.as_deref().unwrap();
            assert_eq!(
                credits.weekly_cycles[1].usage.reference_limit_usd,
                Some(3.5 * (100. / 85.))
            );
            for (basis, cost) in [(&history, 6.75), (credits, 3.5)] {
                let previous = &basis.weekly_cycles[1];
                let current = &basis.weekly_cycles[0];
                assert_eq!(previous.ended_at, Some(history_at(900_000)));
                assert_eq!(previous.usage.tokens, 620_000);
                assert_eq!(previous.usage.estimated_cost_usd, Some(cost));
                let estimate = previous.usage.subscription_estimate.as_ref().unwrap();
                assert_eq!(estimate.cutoff_ms, HISTORY_START + 600_000);
                assert_ne!(estimate.hidden_reason.as_deref(), Some("conflict"));
                assert_eq!(current.started_at, history_at(900_000));
                assert_eq!(current.usage.tokens, 930_000);
                assert_eq!(current.usage.estimated_cost_usd, Some(3. * cost));
                assert_eq!(basis.weekly_cycle.as_ref(), Some(&current.usage));
                assert_eq!(
                    current
                        .usage
                        .subscription_estimate
                        .as_ref()
                        .unwrap()
                        .weekly_credits,
                    Some(5_250.)
                );
            }
        }
    }

    #[test]
    fn late_successor_before_an_ordered_tail_revokes_the_cached_history_reference() {
        let dir = tempfile::tempdir().unwrap();
        let store = Storage::open(&dir.path().join("weeks.db")).unwrap();
        let new = |at, p| history_sample(900_000, at, p);
        let previous = |points: &[Point]| {
            history_poll(
                &store,
                points,
                &[history_bill(500_000, "gpt-6-astra")],
                None,
            )
            .credit_usage
            .unwrap()
            .weekly_cycles[1]
                .usage
                .reference_limit_usd
        };
        assert_eq!(
            previous(&[
                history_sample(0, 600_000, 85.),
                history_sample(0, 2_000_000, 85.),
                new(2_100_000, 0.),
                new(2_400_000, 5.),
            ]),
            Some(3.5 * (100. / 85.))
        );
        // Outside the bounded server echo horizon, but before the last old poll.
        assert_eq!(previous(&[new(1_950_000, 0.)]), None);
    }

    #[test]
    fn first_server_baseline_can_revoke_an_omp_only_cutover_after_the_echo_horizon() {
        let dir = tempfile::tempdir().unwrap();
        let store = Storage::open(&dir.path().join("weeks.db")).unwrap();
        let bills = [history_bill(500_000, "gpt-6-astra")];
        let old = |at| history_sample(0, at, 85.);
        let new = |at, p| history_sample(900_000, at, p);
        history_refresh(&store, &[], &bills, None, Some(old(600_000)));
        let logs = [old(1_200_000), new(1_500_000, 0.), new(1_900_000, 5.)];
        let first = history_poll(&store, &logs, &bills, None);
        assert!(first.credit_usage.unwrap().weekly_cycles[1]
            .usage
            .reference_limit_usd
            .is_some());
        let revised = history_refresh(&store, &[], &bills, None, Some(new(2_200_000, 85.)));
        let credit = revised.credit_usage.unwrap();
        let previous = &credit.weekly_cycles[1].usage;
        assert_eq!(previous.reference_limit_usd, None);
        assert_eq!(
            previous
                .subscription_estimate
                .as_ref()
                .unwrap()
                .hidden_reason
                .as_deref(),
            Some("conflict")
        );
    }

    #[test]
    fn repairs_both_persisted_idle_boundaries_without_losing_post_exhaustion_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cycles.db");
        let store = Storage::open(&path).unwrap();
        let events = [
            history_bill(10_000, "gpt-6-astra"),
            history_bill(780_000, "gpt-6-astra"),
        ];
        let fixed = [
            history_sample(0, 20_000, 100.),
            history_sample(900_000, 920_000, 0.),
            history_sample(900_000, 950_000, 10.),
        ];
        history_poll(&store, &fixed, &events, None);
        for basis in [true, false] {
            let key = cycle_storage_key(basis);
            let mut saved = store.load_reset_cycles("codex", "one", key).unwrap();
            saved[1].cycle.ended_at = Some(history_at(350_000));
            saved[1].recovery.baseline_tokens = 310_000;
            for (start, end) in [(350_000, 660_000), (660_000, 900_000)] {
                let mut ghost = saved[0].clone();
                ghost.cycle.started_at = history_at(start);
                ghost.cycle.scheduled_reset_at = history_at(start + HISTORY_WEEK);
                ghost.cycle.ended_at = Some(history_at(end));
                ghost.cycle.usage.quota_used_percent = Some(0.);
                ghost.cycle.usage.tokens = if start == 660_000 { 310_000 } else { 0 };
                ghost.recovery.baseline_tokens = ghost.cycle.usage.tokens;
                saved.push(ghost);
            }
            store
                .save_reset_cycles("codex", "one", key, &saved)
                .unwrap();
        }
        drop(store);
        let idle = [346_000, 350_000, 645_000, 660_000].map(|t| history_sample(t, t + 500, 0.));
        let store = Storage::open(&path).unwrap();
        // The bill from the second floating window is missing on upgrade.
        // An equally large payment in the first span must not cover its loss.
        let unrelated = history_bill(500_000, "gpt-6-astra");
        let incomplete = history_poll(&store, &idle, &[events[0].clone(), unrelated], None);
        for basis in [&incomplete, incomplete.credit_usage.as_deref().unwrap()] {
            let old = &basis.weekly_cycles[1].usage;
            assert_eq!(old.tokens, 930_000);
            assert!(!old.estimate_complete);
        }
        drop(store);
        let store = Storage::open(&path).unwrap();
        let usage = history_poll(&store, &[], &events, None);
        for basis in [true, false] {
            let saved = store
                .load_reset_cycles("codex", "one", cycle_storage_key(basis))
                .unwrap();
            assert_eq!(saved.len(), 2);
            assert_eq!(saved[1].cycle.ended_at, Some(history_at(900_000)));
            assert_eq!(saved[1].cycle.usage.tokens, 620_000);
            assert!(saved[1].cycle.usage.estimate_complete);
        }
        let credit = &usage.credit_usage.unwrap().weekly_cycles[1].usage;
        assert_eq!(credit.estimated_cost_usd, Some(3.5));
        assert_eq!(credit.reference_limit_usd, Some(3.5));
    }

    #[test]
    fn missing_cache_detail_and_missing_retained_balance_stay_unknown_on_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        let points = [
            history_sample(0, 0, 0.),
            history_sample(0, 20_000, 5.),
            history_sample(100_000, 100_000, 0.),
        ];
        let events = [
            cached_bill(5_000, "gpt-6-astra"),
            history_bill(10_000, "gpt-6-astra"),
        ];
        // The second, otherwise priced request has no cache counters. When
        // only its balance survives, it must not inherit the first one's rate.
        for count in [2, 1, 2] {
            let store = Storage::open(&path).unwrap();
            let usage = history_poll(&store, &points, &events[..count], None);
            for basis in [&usage, usage.credit_usage.as_deref().unwrap()] {
                let week = &basis.weekly_cycles.last().unwrap().usage;
                assert_eq!(week.tokens, 310_110);
                assert_eq!(week.estimate_complete, count == 2);
                let models = &week.model_breakdown.as_ref().unwrap().models;
                let known = models.iter().find(|m| m.model == "gpt-6-astra").unwrap();
                if count == 2 {
                    assert_eq!((known.cache_read_tokens, known.prompt_tokens), (None, None));
                } else {
                    assert_eq!(
                        (known.cache_read_tokens, known.prompt_tokens),
                        (Some(25), Some(100))
                    );
                    let missing = models.iter().find(|m| m.model == "Other").unwrap();
                    assert_eq!(missing.total_tokens, 310_000);
                    assert_eq!(
                        (missing.cache_read_tokens, missing.prompt_tokens),
                        (None, None)
                    );
                }
            }
        }
    }

    #[test]
    fn history_reference_prices_only_closed_credit_subtotals_and_rechecks_sealed_weeks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("weeks.db");
        let store = Storage::open(&path).unwrap();
        let points = [
            history_sample(0, 5_000, 1.),
            history_sample(1_000, 15_000, 3.),
            history_sample(0, 20_000, 5.),
            history_sample(100_000, 100_000, 0.),
            history_sample(100_000, 120_000, 50.),
            history_sample(200_000, 200_000, 0.),
            history_sample(200_000, 220_000, 25.),
        ];
        let events = [
            history_bill(10_000, "unlisted-model"),
            history_bill(20_000, "gpt-6-astra"),
            history_bill(30_000, "gpt-6-astra"),
            history_bill(115_000, "gpt-6-astra"),
            history_bill(125_000, "gpt-6-astra"),
            history_bill(215_000, "gpt-6-astra"),
        ];
        let history = history_poll(&store, &points, &events, None);
        assert!(history
            .weekly_cycles
            .iter()
            .all(|c| c.usage.reference_limit_usd.is_none()));
        let cycles = history.credit_usage.unwrap().weekly_cycles;
        assert_eq!(cycles[0].usage.reference_limit_usd, None);
        for (index, limit, reason) in [(1, 7., "incompleteCoverage"), (2, 70., "incompletePricing")]
        {
            let p = &cycles[index].usage;
            let s = p.subscription_estimate.as_ref().unwrap();
            assert_eq!(p.reference_limit_usd, Some(limit));
            assert_eq!(p.estimated_cost_usd, Some(3.5));
            assert_eq!(s.local_credits, Some(87.5));
            assert_eq!(s.pricing_complete, index == 1);
            assert_eq!(s.weekly_credits, None);
            assert_eq!(s.hidden_reason.as_deref(), Some(reason));
        }
        // Simulate a prefix saved by a version without the derived field and with a stale conflict reason.
        let mut old = store
            .load_reset_cycles("codex", "one", cycle_storage_key(true))
            .unwrap();
        for row in &mut old {
            row.cycle.usage.reference_limit_usd = None;
            if let Some(estimate) = row.cycle.usage.subscription_estimate.as_mut() {
                estimate.hidden_reason = Some("conflict".into());
            }
        }
        store
            .save_reset_cycles("codex", "one", cycle_storage_key(true), &old)
            .unwrap();
        drop(store);
        let sealed = |points: &[Point]| {
            history_poll(&Storage::open(&path).unwrap(), points, &[], Some(200_000))
                .credit_usage
                .unwrap()
                .weekly_cycles
        };
        let restored = sealed(&[]);
        assert_eq!(restored[1].usage.reference_limit_usd, Some(7.));
        assert_eq!(restored[2].usage.reference_limit_usd, Some(70.));
        assert_eq!(
            restored[1]
                .usage
                .subscription_estimate
                .as_ref()
                .and_then(|s| s.hidden_reason.as_deref()),
            Some("incompleteCoverage")
        );
        assert_eq!(
            restored[2]
                .usage
                .subscription_estimate
                .as_ref()
                .and_then(|s| s.hidden_reason.as_deref()),
            Some("incompletePricing")
        );
        // A major contradiction (>2pp) at the same instant still invalidates that week only.
        let disputed = sealed(&[history_sample(0, 20_000, 10.)]);
        assert_eq!(disputed[2].usage.reference_limit_usd, None);
        assert_eq!(
            disputed[2]
                .usage
                .subscription_estimate
                .as_ref()
                .and_then(|s| s.hidden_reason.as_deref()),
            Some("conflict")
        );
        assert_eq!(disputed[1].usage.reference_limit_usd, Some(7.));
        // A non-jitter rival reset (> 5 min) still invalidates that week.
        let other_reset = sealed(&[history_sample(100_000 - 400_000, 115_000, 25.)]);
        assert_eq!(other_reset[1].usage.reference_limit_usd, None);
        assert_eq!(sealed(&[])[2].usage.reference_limit_usd, None);
    }

    #[test]
    fn history_reference_keeps_the_legacy_exhaustion_cut_and_requires_an_unbroken_plateau() {
        let dir = tempfile::tempdir().unwrap();
        let store = Storage::open(&dir.path().join("weeks.db")).unwrap();
        let points = [
            history_sample(0, 10_000, 99.),
            history_sample(0, 40_000, 100.),
            history_sample(0, 50_000, 100.),
            history_sample(HISTORY_WEEK, HISTORY_WEEK, 0.),
        ];
        let events = [
            history_bill(20_000, "gpt-6-astra"),
            history_bill(30_000, "gpt-6-astra"),
        ];
        let history = history_poll(&store, &points, &events, None);
        assert_eq!(
            history.credit_usage.unwrap().weekly_cycles[1]
                .usage
                .reference_limit_usd,
            Some(7.)
        );
        let key = cycle_storage_key(true);
        let mut old = store.load_reset_cycles("codex", "one", key).unwrap();
        old[1].exhausted_at = Some(history_at(20_000));
        old[1].cycle.usage.subscription_estimate = None;
        store.save_reset_cycles("codex", "one", key, &old).unwrap();
        let revised = history_poll(&store, &[], &events, None)
            .credit_usage
            .unwrap();
        let usage = &revised.weekly_cycles[1].usage;
        assert_eq!(usage.reference_limit_usd, Some(3.5));
        assert_eq!(usage.estimated_cost_usd, Some(3.5));
        let s = usage.subscription_estimate.as_ref().unwrap();
        assert_eq!(s.cutoff_ms, HISTORY_START + 20_000);
        assert_eq!(s.weekly_credits, None);
        let late = history_poll(&store, &[history_sample(0, 25_000, 99.)], &events, None);
        assert_eq!(
            late.credit_usage.unwrap().weekly_cycles[1]
                .usage
                .reference_limit_usd,
            None
        );
    }

    fn replay_sealed_weeks(late: Late) {
        use crate::storage::codex_archive::{checkpoint, Replay};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("timeline.db");
        let pi_dir = dir.path().join("pi");
        std::fs::create_dir(&pi_dir).unwrap();
        let home = dir.path().join("omp");
        let sessions = omp_home(&home);
        let owner = crate::hashing::sha256_hex(b"owner");
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        const START: i64 = 1_800_000_000_000;
        const WEEK: i64 = 604_800_000;
        let at = |ms| DateTime::from_timestamp_millis(ms).unwrap();
        let events = [10_000, 2 * WEEK + 10_000].map(|at| cached_bill(at, "gpt-6-astra"));
        let scan = |week: i64, dt: i64, percent: f64| {
            let storage = Storage::open(&path).unwrap();
            let ms = START + week * WEEK + dt;
            let now = at(ms);
            let live = Point {
                at_ms: ms,
                reset_ms: START + (week + 1) * WEEK,
                percent,
            };
            let previous = storage.archive_cutoff("one", "rates", now).unwrap();
            let pi = pi_usage::retain_codex_in(&storage, &pi_dir, Some("one"), previous).unwrap();
            let request = Replay {
                id: "one",
                pricing: "rates",
                native: &[],
            };
            let omp =
                omp_usage::retain_home(&storage, &home, now, Some("owner"), Some((None, &request)))
                    .unwrap();
            let from = omp.replay_from;
            let retained = &events[events
                .partition_point(|e| from.is_some_and(|cut| e.timestamp < cut))
                ..events.partition_point(|e| e.timestamp <= now)];
            let native = Evidence {
                activity: retained
                    .iter()
                    .map(|e| {
                        let t = e.timestamp.timestamp_millis();
                        (t, t)
                    })
                    .collect(),
                complete: true,
                ..Default::default()
            };
            storage.codex_refresh(|db|{
                let timeline=observations::observe_from(db,"one",Scan{now:ms,live:&[live],codex:&native,omp:&omp.evidence,pi:&pi.evidence},from)?;
                let usage=build(db,"one",&Inputs{now,quotas:&[],events:retained,omp:&omp,pi:&pi,timeline:&timeline},&api,&credits)?;
                let credit=usage.credit_usage.as_deref().unwrap();
                for cycle in &usage.weekly_cycles {
                    let priced=credit.weekly_cycles.iter().find(|c|c.started_at==cycle.started_at).unwrap();
                    assert_eq!(cycle.usage.subscription_estimate,priced.usage.subscription_estimate);
                    if cycle.started_at == at(START) && ms >= START + 10_000 {
                        for period in [&cycle.usage, &priced.usage] {
                            let model = &period.model_breakdown.as_ref().unwrap().models[0];
                            assert_eq!(
                                (model.cache_read_tokens, model.prompt_tokens),
                                (Some(25), Some(100))
                            );
                        }
                    }
                }
                checkpoint(db,&request,omp.owner.as_deref(),now,&usage.weekly_cycles)?;
                let shadow:f64=db.query_row("SELECT coalesce(sum(shadow_pp),0) FROM quota_steps WHERE identity_key='one'",[],|r|r.get(0))?;
                Ok((usage.weekly_cycles,shadow,from))
            }).unwrap()
        };
        for week in 0..=2 {
            scan(week, 0, 0.);
            if week == 2 && matches!(late, Late::Contradiction) {
                let original = sessions.join("original.jsonl");
                let start = START + 2 * WEEK + 6000;
                fs::write(
                    &original,
                    omp_message(start, "original", 100000, "standard", false),
                )
                .unwrap();
                scan(2, 7000, 0.);
                fs::write(
                    &original,
                    omp_message(start, "original", 100000, "standard", true),
                )
                .unwrap();
            }
            scan(week, 15000, 6.);
            if week == 1 {
                scan(week, 315000, 6.);
                scan(week, 615000, 6.);
            }
        }
        scan(3, 0, 0.);
        scan(9, 0, 0.);
        let (sealed, shadow, cut) = scan(9, 15000, 0.);
        assert_eq!(cut, Some(at(START + 3 * WEEK)));
        fn cycle(cycles: &[ResetCycleUsage], week: i64) -> &ResetCycleUsage {
            cycles
                .iter()
                .find(|c| c.started_at.timestamp_millis() == START + week * WEEK)
                .unwrap()
        }
        let limit = |cycles: &[ResetCycleUsage], week: i64| {
            cycle(cycles, week)
                .usage
                .subscription_estimate
                .as_ref()
                .unwrap()
                .weekly_credits
        };
        assert!(limit(&sealed, 0).is_some() && limit(&sealed, 2).is_some());
        assert_eq!(shadow, 6.);
        if matches!(late, Late::Damage) {
            let estimate = |rows: &[ResetCycleUsage]| {
                cycle(rows, 2).usage.subscription_estimate.clone().unwrap()
            };
            assert!(estimate(&sealed).coverage_complete);
            let start = START + 2 * WEEK + 6000;
            let root = sessions.join("--project--");
            fs::create_dir_all(&root).unwrap();
            let file = root.join(format!(
                "{}_{:08x}-{:04x}-7000-8000-123456789abc.jsonl",
                at(start).format("%Y-%m-%dT%H-%M-%S-%3fZ"),
                start >> 16,
                start & 0xffff,
            ));
            fs::write(&file, [0; 1024]).unwrap();
            fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(at(start + 1000).into())
                .unwrap();
            // Cold damage blocks the present scan; only the warm, verified
            // clock can localize it and reopen the sealed prefix.
            scan(9, 30000, 0.);
            for t in [45000, 60000, 75000, 90000] {
                if t == 75000 {
                    fs::remove_file(&file).unwrap();
                }
                let (weeks, shadow, from) = scan(9, t, 0.);
                assert_eq!(from.is_none(), t == 45000);
                assert_eq!(cycle(&weeks, 0), cycle(&sealed, 0));
                assert_eq!(cycle(&weeks, 1), cycle(&sealed, 1));
                assert_eq!(shadow, 6.);
                let current = estimate(&weeks);
                assert!(!current.coverage_complete);
                assert!(current.reference && current.weekly_credits.is_some());
                assert_eq!(current.local_credits, estimate(&sealed).local_credits);
            }
            return;
        }
        if matches!(late, Late::Contradiction) {
            assert_eq!(cycle(&sealed, 2).usage.tokens, 100110);
            let other = sessions.join("copy.jsonl");
            fs::write(
                &other,
                omp_message(START + 2 * WEEK + 6000, "another", 100000, "standard", true),
            )
            .unwrap();
            for t in [30000, 45000, 60000] {
                if t == 60000 {
                    fs::remove_file(&other).unwrap();
                }
                let (cycles, shadow, cut) = scan(9, t, 0.);
                if t == 30000 {
                    assert_eq!(cut, None);
                }
                assert_eq!(cycle(&cycles, 0), cycle(&sealed, 0));
                assert_eq!(cycle(&cycles, 1), cycle(&sealed, 1));
                assert_eq!(shadow, 6.);
                assert_eq!(cycle(&cycles, 2).usage.tokens, 100110);
                let s = cycle(&cycles, 2)
                    .usage
                    .subscription_estimate
                    .as_ref()
                    .unwrap();
                // Contradictory OMP copy revokes strict coverage without falsely
                // reporting a quota reading conflict.
                assert!(!s.coverage_complete);
                assert_ne!(s.hidden_reason.as_deref(), Some("conflict"));
            }
            return;
        }
        if matches!(late, Late::Pending) {
            let file = sessions.join("late.jsonl");
            let header = json!({"type":"session","id":"late"});
            for (t, offset, invalidated) in [
                (30000, Some(9000_i64), true),
                (45000, Some(8000), true),
                (60000, None, true),
                (75000, None, false),
            ] {
                if let Some(offset) = offset {
                    let start = START + 2 * WEEK + offset;
                    let question = json!({"type":"message","id":"question","timestamp":start,"message":{"role":"user","provider":"openai-codex"}});
                    let pending = json!({"type":"message","timestamp":start+10,"id":"stream","parentId":"question",
                      "message":{"role":"assistant","provider":"openai-codex","model":"gpt-6-astra","stopReason":"streaming","usage":{"input":500}}});
                    fs::write(&file, format!("{header}\n{question}\n{pending}\n")).unwrap();
                    // The old turn just appeared in a live journal. Use the
                    // simulated poll clock for mtime, not the test host's date.
                    fs::File::options()
                        .write(true)
                        .open(&file)
                        .unwrap()
                        .set_modified(at(START + 9 * WEEK + t).into())
                        .unwrap();
                } else if t == 60000 {
                    fs::remove_file(&file).unwrap();
                }
                let (cycles, shadow, cut) = scan(9, t, 0.);
                assert_eq!(cut.is_none(), invalidated);
                assert_eq!(cycle(&cycles, 0), cycle(&sealed, 0));
                assert_eq!(cycle(&cycles, 1), cycle(&sealed, 1));
                assert_eq!(shadow, 6.);
                // Stale (>2h) open turn from 7 weeks ago no longer poisons week 2.
                assert!(limit(&cycles, 2).is_some());
            }
            return;
        }
        let late = pi_dir.join("late.jsonl");
        std::fs::write(&late,json!({"type":"model_usage","id":"late","timestamp":START+12000,"provider":"openai-codex","model":"other","usage":{"input":100}}).to_string()+"\n").unwrap();
        let (revised, shadow, cut) = scan(9, 30000, 0.);
        assert_eq!(cut, None);
        assert!(
            !cycle(&revised, 0)
                .usage
                .subscription_estimate
                .as_ref()
                .unwrap()
                .coverage_complete
        );
        assert_eq!(shadow, 6.);
        Storage::open(&path)
            .unwrap()
            .record_omp_images(
                &owner,
                &[("img".into(), START + WEEK + 14000, START + WEEK + 14000)],
            )
            .unwrap();
        for (t, reopened) in [(45000, true), (60000, false)] {
            let (cycles, shadow, cut) = scan(9, t, 0.);
            assert_eq!(cut.is_none(), reopened);
            assert_eq!(shadow, 0.);
            assert!(
                !cycle(&cycles, 0)
                    .usage
                    .subscription_estimate
                    .as_ref()
                    .unwrap()
                    .coverage_complete
            );
            assert_eq!(cycle(&cycles, 2), cycle(&sealed, 2));
        }
    }

    fn native_week_poll<'a>(
        homes: &'a [PathBuf],
        api: &'a ModelPricing,
        credits: &'a ModelPricing,
        start: i64,
    ) -> impl Fn(&Storage, i64, f64) -> UsageHistory + 'a {
        move |storage, t, p| {
            let now = DateTime::from_timestamp_millis(start + t * 1000).unwrap();
            let (events, native, _) =
                scan_codex_with_evidence(storage, homes, Some("one"), Some("account"), None, now)
                    .unwrap();
            let idle = Evidence {
                complete: true,
                ..Default::default()
            };
            let live = Point {
                at_ms: now.timestamp_millis(),
                reset_ms: start + 604800000,
                percent: p,
            };
            storage
                .codex_refresh(|db| {
                    let timeline = observations::observe(
                        db,
                        "one",
                        Scan {
                            now: live.at_ms,
                            live: &[live],
                            codex: &native,
                            omp: &idle,
                            pi: &idle,
                        },
                    )?;
                    build(
                        db,
                        "one",
                        &Inputs {
                            now,
                            quotas: &[weekly_quota(live)],
                            events: &events,
                            omp: &Default::default(),
                            pi: &Default::default(),
                            timeline: &timeline,
                        },
                        api,
                        credits,
                    )
                })
                .unwrap()
        }
    }

    fn native_bill(sessions: &Path, start: i64, t: i64, model: &str, input: u64, output: u64) {
        let id = format!("request-{t}");
        let meta = json!({"type":"session_meta","payload":{"id":id,"account_id":"account"}});
        let row = json!({
            "type":"event_msg", "timestamp":DateTime::from_timestamp_millis(start + t * 1000).unwrap(),
            "payload":{"type":"token_count","model":model,"service_tier":"standard","response_id":id,
                "info":{"last_token_usage":{
                    "input_tokens":input,"output_tokens":output,"total_tokens":input + output
                }}}
        });
        fs::write(
            sessions.join(format!("{id}.jsonl")),
            format!("{meta}\n{row}\n"),
        )
        .unwrap();
    }

    #[test]
    fn recorded_week_uses_correlated_zero_and_requires_a_payment_for_every_rise() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let sessions = home.join("sessions");
        fs::create_dir(&sessions).unwrap();
        let sample = |seconds: i64, percent| Point {
            at_ms: start + seconds * 1000,
            reset_ms: start + 604_800_000,
            percent,
        };
        let poll = |t, p, points: Vec<Point>| {
            let store = Storage::open(&home.join("ledger.db")).unwrap();
            let live = sample(t, p);
            let now = DateTime::from_timestamp_millis(live.at_ms).unwrap();
            let (events, mut native, _) = scan_codex_with_evidence(
                &store,
                std::slice::from_ref(&home),
                Some("one"),
                Some("account"),
                None,
                now,
            )
            .unwrap();
            // Both sources have unclosed legacy records. Those are not
            // evidence of a bill, nor proof that a jump was external.
            native.complete = false;
            native.activity.push((start - 60_000, i64::MAX));
            let omp = Evidence {
                points,
                activity: vec![(start - 90_000, i64::MAX)],
                ..Default::default()
            };
            let mut linked = omp_usage::OmpUsage::default();
            linked.owner = Some("one".into());
            store
                .codex_refresh(|db| {
                    let timeline = observations::observe(
                        db,
                        "one",
                        Scan {
                            now: live.at_ms,
                            live: &[live],
                            codex: &native,
                            omp: &omp,
                            pi: &Evidence {
                                complete: true,
                                ..Default::default()
                            },
                        },
                    )?;
                    build(
                        db,
                        "one",
                        &Inputs {
                            now,
                            quotas: &[weekly_quota(live)],
                            events: &events,
                            omp: &linked,
                            pi: &Default::default(),
                            timeline: &timeline,
                        },
                        &api,
                        &credits,
                    )
                })
                .unwrap()
                .credit_usage
                .unwrap()
                .weekly_cycle
                .unwrap()
                .subscription_estimate
                .unwrap()
        };
        native_bill(&sessions, start, 1, "gpt-6-astra", 0, 20_000);
        native_bill(&sessions, start, 15, "gpt-6-astra", 0, 10_000);
        native_bill(&sessions, start, 50, "gpt-6-astra", 0, 10_000);
        // Below 5% still withholds weekly estimate.
        let first = poll(60, 4., vec![sample(10, 0.), sample(45, 4.)]);
        assert_eq!(first.weekly_credits, None);
        // Once >= 5%, local-records reference works directly without requiring
        // per-step bill matching or failing on 1-second reset jitter.
        let jittered = Point {
            reset_ms: sample(105, 5.).reset_ms + 1000,
            ..sample(105, 5.)
        };
        let reached = poll(120, 5., vec![jittered]);
        assert!(reached.reference && reached.pricing_complete && !reached.coverage_complete);
        assert_eq!(reached.hidden_reason, None);
        assert_eq!(reached.suspected_external_pp, None);
        assert_eq!(reached.denominator_percent, None);
        assert_eq!(reached.shared_used_percent, Some(5.));
        assert_eq!(reached.local_credits, Some(50.));
        assert_eq!(reached.weekly_credits, Some(1000.));

        native_bill(&sessions, start, 100, "gpt-6-astra", 0, 10_000);
        let s = poll(150, 5., vec![sample(135, 5.)]);
        assert!(s.reference && s.pricing_complete && !s.coverage_complete);
        assert_eq!(s.local_credits, Some(62.5));
        assert_eq!(s.weekly_credits, Some(1250.));

        native_bill(&sessions, start, 500, "gpt-6-astra", 0, 10_000);
        let after_sleep = poll(750, 10., vec![sample(720, 10.)]);
        assert_eq!(after_sleep.weekly_credits, Some(750.));
        assert!(after_sleep.reference);
        assert_eq!(poll(760, 10., vec![]).weekly_credits, Some(750.));

        native_bill(&sessions, start, 770, "unlisted-model", 0, 10_000);
        let partial = poll(780, 10., vec![sample(775, 10.)]);
        assert_eq!(partial.weekly_credits, None);
        assert!(!partial.reference && !partial.pricing_complete);
    }

    #[test]
    fn nonzero_week_projects_only_credits_after_first_read_through_cutoff_on_reopen() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let sessions = home.join("sessions");
        fs::create_dir(&sessions).unwrap();
        let scan = native_week_poll(std::slice::from_ref(&home), &api, &credits, start);
        let poll = |t, p| scan(&Storage::open(&home.join("ledger.db")).unwrap(), t, p);
        let bill =
            |t, input, output| native_bill(&sessions, start, t, "gpt-6-astra", input, output);

        // These $1.50 belong to the weekly subtotal, not the measured interval.
        bill(5, 0, 10_000);
        bill(10, 0, 20_000);
        for (t, p, local) in [(10, 31.25, 37.5), (20, 36.2499, 125.)] {
            if t == 20 {
                // Long context costs $6.75 at API rates but only 87.5 credits.
                bill(15, 300_000, 10_000);
            }
            let usage = poll(t, p);
            let period = usage.weekly_cycle.as_ref().unwrap();
            let s = period.subscription_estimate.as_ref().unwrap();
            assert_eq!(s.local_credits, Some(local));
            assert_eq!(s.shared_used_percent, Some(p));
            assert_eq!(s.weekly_credits, None);
            assert!(s.interval.is_none());
        }

        bill(30, 0, 40_000);
        for t in [30, 45] {
            let usage = poll(t, 36.25);
            let priced = usage.credit_usage.as_deref().unwrap();
            let raw = usage.weekly_cycle.as_ref().unwrap();
            let s = raw.subscription_estimate.as_ref().unwrap();
            for (basis, cost) in [(&usage, 10.25), (priced, 7.)] {
                let period = basis.weekly_cycle.as_ref().unwrap();
                assert_eq!(period.estimated_cost_usd, Some(cost));
                assert_eq!(period.quota_used_percent, Some(36.25));
                assert_eq!(period.subscription_estimate.as_ref(), Some(s));
                assert_eq!(
                    basis.weekly_cycles[0].usage.subscription_estimate.as_ref(),
                    Some(s)
                );
            }
            let interval = s.interval.as_ref().unwrap();
            assert_eq!(interval.start_ms, start + 10_000);
            assert_eq!(interval.start_percent, 31.25);
            assert_eq!(interval.local_credits, 137.5);
            assert_eq!(s.cutoff_ms, start + t * 1000);
            assert_eq!(s.local_credits, Some(175.));
            assert_eq!(s.shared_used_percent, Some(36.25));
            assert_eq!(s.weekly_credits, Some(2750.));
            assert_eq!(s.suspected_external_pp, None);
            assert_eq!(s.denominator_percent, None);
            assert_eq!(s.hidden_reason, None);
            assert!(s.pricing_complete && s.coverage_complete);
        }
    }

    #[test]
    fn unpriced_prefix_does_not_price_or_disqualify_a_later_measured_interval() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let sessions = home.join("sessions");
        fs::create_dir(&sessions).unwrap();
        let store = Storage::open(&home.join("ledger.db")).unwrap();
        let poll = native_week_poll(std::slice::from_ref(&home), &api, &credits, start);
        native_bill(&sessions, start, 5, "unlisted-model", 0, 10_000);
        poll(&store, 10, 31.);
        native_bill(&sessions, start, 15, "gpt-6-astra", 0, 10_000);
        let usage = poll(&store, 20, 36.);
        let s = usage.weekly_cycle.unwrap().subscription_estimate.unwrap();
        assert!(!s.pricing_complete);
        assert_eq!(s.weekly_credits, Some(250.));
        assert_eq!(s.interval.unwrap().local_credits, 12.5);
    }

    #[test]
    fn nonzero_week_revokes_interval_on_unmatched_jump_or_unpriced_request() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        for unpriced in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().to_path_buf();
            let sessions = home.join("sessions");
            fs::create_dir(&sessions).unwrap();
            let store = Storage::open(&home.join("ledger.db")).unwrap();
            let poll = native_week_poll(std::slice::from_ref(&home), &api, &credits, start);
            poll(&store, 10, 31.);
            native_bill(&sessions, start, 15, "gpt-6-astra", 0, 10_000);
            let eligible = poll(&store, 20, 36.);
            let period = eligible.weekly_cycle.as_ref().unwrap();
            assert_eq!(
                period
                    .subscription_estimate
                    .as_ref()
                    .unwrap()
                    .weekly_credits,
                Some(250.)
            );

            if unpriced {
                native_bill(&sessions, start, 25, "unlisted-model", 0, 10_000);
            }
            let usage = poll(&store, 30, 37.);
            for basis in [&usage, usage.credit_usage.as_deref().unwrap()] {
                let period = basis.weekly_cycle.as_ref().unwrap();
                let s = period.subscription_estimate.as_ref().unwrap();
                assert_eq!(s.pricing_complete, !unpriced);
                assert_eq!(s.shared_used_percent, Some(37.));
                assert_eq!(s.weekly_credits, None);
                assert!(s.interval.is_none());
            }
        }
    }

    #[test]
    fn native_cumulative_continuity_is_independent_of_last_only_rows_and_optional_totals() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let meta = json!({"type":"session_meta","payload":{"id":"live","account_id":"account"}});
        let mixed = [
            json!({"total_token_usage":{"output_tokens":10000}}),
            json!({"last_token_usage":{"output_tokens":10000}}),
            json!({"total_token_usage":{"output_tokens":30000}}),
        ];
        let billed = json!({"input_tokens":100000,"output_tokens":10000,
            "reasoning_output_tokens":5000,"total_tokens":110000});
        let mut omitted = billed.clone();
        omitted.as_object_mut().unwrap().remove("total_tokens");
        let both = |total: &Value| json!({"last_token_usage":billed,"total_token_usage":total});
        for (infos, tokens, requests) in [
            (mixed.to_vec(), 30000, 3),
            (vec![both(&billed), both(&omitted)], 110000, 1),
            (vec![both(&omitted), both(&billed)], 110000, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().to_path_buf();
            let sessions = home.join("sessions");
            fs::create_dir(&sessions).unwrap();
            let path = home.join("ledger.db");
            let store = Storage::open(&path).unwrap();
            let poll = native_week_poll(std::slice::from_ref(&home), &api, &credits, start);
            poll(&store, 0, 0.);
            let mut lines = format!("{meta}\n");
            for (i, info) in infos.iter().enumerate() {
                let mut row = json!({"type":"event_msg",
                    "timestamp":DateTime::from_timestamp_millis(start + 3000 + i as i64*2000).unwrap(),
                    "payload":{"type":"token_count","model":"gpt-6-astra","service_tier":"standard","info":info}});
                if requests == 3 {
                    row["payload"]["response_id"] = json!(format!("native-{i}"));
                }
                lines.push_str(&row.to_string());
                lines.push('\n');
            }
            fs::write(sessions.join("native.jsonl"), &lines).unwrap();
            let check = |history: UsageHistory| {
                for basis in [&history, history.credit_usage.as_deref().unwrap()] {
                    let cycle = &basis.weekly_cycles[0];
                    let period = &cycle.usage;
                    let s = period.subscription_estimate.as_ref().unwrap();
                    assert_eq!(period.tokens, tokens, "{lines}");
                    assert_eq!(
                        cycle.model_usage.as_ref().unwrap()[0].request_count,
                        Some(requests)
                    );
                    assert_eq!(period.estimated_cost_usd, Some(1.5));
                    assert!(period.estimate_complete && s.pricing_complete);
                    assert_eq!(s.local_credits, Some(37.5));
                    assert_eq!(s.weekly_credits, Some(625.));
                }
            };
            check(poll(&store, 15, 6.));
            check(poll(&store, 30, 6.));
            drop(store);
            check(poll(&Storage::open(&path).unwrap(), 45, 6.));
        }
    }

    #[test]
    fn invalid_native_amounts_prevent_extrapolation_from_a_partial_or_zero_token_request() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let meta = json!({"type":"session_meta","payload":{"id":"live","account_id":"account"}});
        let call = |t: i64, id: &str, info: Value| {
            json!({"type":"event_msg",
            "timestamp":DateTime::from_timestamp_millis(start+t*1000).unwrap(),
            "payload":{"type":"token_count","model":"gpt-6-astra","service_tier":"standard",
            "response_id":id,"info":info}})
        };
        let seed = call(
            3,
            "first",
            json!({"total_token_usage":{"output_tokens":10000}}),
        );
        for (info, seeded, tokens, cost, complete) in [
            (
                json!({"last_token_usage":{"input_tokens":"100000","output_tokens":10000}}),
                false,
                10000,
                None,
                false,
            ),
            (
                json!({"last_token_usage":{"output_tokens":10000}}),
                false,
                10000,
                Some(0.5),
                true,
            ),
            (
                json!({"last_token_usage":{"input_tokens":null}}),
                true,
                10000,
                Some(0.5),
                false,
            ),
            (
                json!({"total_token_usage":{"input_tokens":-1,"output_tokens":20000}}),
                true,
                20000,
                Some(0.5),
                false,
            ),
            (
                json!({"total_token_usage":{"output_tokens":20000}}),
                true,
                20000,
                Some(1.0),
                true,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().to_path_buf();
            let sessions = home.join("sessions");
            fs::create_dir(&sessions).unwrap();
            let path = home.join("ledger.db");
            let store = Storage::open(&path).unwrap();
            let poll = native_week_poll(std::slice::from_ref(&home), &api, &credits, start);
            poll(&store, 0, 0.);
            let row = call(5, "native-request", info);
            let lines = if seeded {
                format!("{meta}\n{seed}\n{row}\n")
            } else {
                format!("{meta}\n{row}\n")
            };
            fs::write(sessions.join("native.jsonl"), &lines).unwrap();
            let check = |history: UsageHistory| {
                for basis in [&history, history.credit_usage.as_deref().unwrap()] {
                    let cycle = &basis.weekly_cycles[0];
                    let period = &cycle.usage;
                    let s = period.subscription_estimate.as_ref().unwrap();
                    assert_eq!(period.tokens, tokens, "{lines}");
                    assert_eq!(period.estimated_cost_usd, cost, "{lines}");
                    assert_eq!(period.estimate_complete, complete, "{lines}");
                    assert_eq!(s.pricing_complete, complete);
                    assert_eq!(s.weekly_credits.is_some(), complete, "{s:?} {lines}");
                    if complete {
                        assert_eq!(s.local_credits, cost.map(|amount| amount * 25.));
                    }
                }
            };
            check(poll(&store, 15, 6.));
            check(poll(&store, 30, 6.));
            drop(store);
            check(poll(&Storage::open(&path).unwrap(), 45, 6.));
        }
    }

    #[test]
    fn a_different_session_finishing_at_the_same_time_cannot_release_a_weekly_limit() {
        let api = crate::pricing::test_bundled_pricing();
        let mut credits = crate::pricing::test_bundled_pricing();
        credits.codex_credit_mode = true;
        let start = 1_800_000_000_000;
        let time = |s: i64| DateTime::from_timestamp_millis(start + s * 1000).unwrap();
        let session = |name: &str| json!({"type":"session_meta","payload":{"id":name,"account_id":"account"}});
        let turn = |t, kind: &str| json!({"type":"event_msg","timestamp":time(t),"payload":{"type":kind,"turn_id":"turn"}});
        for same in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().to_path_buf();
            let sessions = home.join("sessions");
            fs::create_dir(&sessions).unwrap();
            let file = sessions.join("first.jsonl");
            let scan = native_week_poll(std::slice::from_ref(&home), &api, &credits, start);
            let poll = |t, p| {
                let storage = Storage::open(&home.join("weekly.db")).unwrap();
                scan(&storage, t, p).weekly_cycles[0]
                    .usage
                    .subscription_estimate
                    .clone()
                    .unwrap()
            };
            assert!(poll(0, 0.).weekly_credits.is_none());
            let paid = json!({"type":"event_msg","timestamp":time(10),"payload":{"type":"token_count","model":"gpt-6-astra","response_id":"paid",
                "info":{"last_token_usage":{"input_tokens":101,"output_tokens":10,"total_tokens":111}}}});
            fs::write(
                sessions.join("billed.jsonl"),
                format!("{}\n{paid}\n", session("billed")),
            )
            .unwrap();
            fs::write(
                &file,
                format!("{}\n{}\n", session("first"), turn(5, "task_started")),
            )
            .unwrap();
            let pending = poll(15, 6.);
            assert!(pending.local_credits.is_some_and(|c| c > 0.));
            // Fresh open turn withholds strict exclusive coverage while keeping
            // the clearly labelled local-records reference available.
            assert!(!pending.coverage_complete);
            let (dest, id) = if same {
                (file, "first")
            } else {
                fs::remove_file(&file).unwrap();
                (sessions.join("other.jsonl"), "other")
            };
            fs::write(
                dest,
                format!(
                    "{}\n{}\n{}\n",
                    session(id),
                    turn(5, "task_started"),
                    turn(12, "task_complete")
                ),
            )
            .unwrap();
            for t in [30, 45] {
                let estimate = poll(t, 6.);
                assert_eq!(estimate.local_credits, pending.local_credits);
                assert_eq!(estimate.coverage_complete, same, "{estimate:?}");
            }
        }
    }
}
