use super::*;
use crate::storage::StorageError;
use rusqlite::Connection;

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
    for row in api_saved.iter_mut().chain(&mut credit_saved) {
        let reset = row.cycle.scheduled_reset_at.timestamp_millis();
        if let Some(at) = row
            .exhausted_at
            .filter(|_| row.cycle.usage.subscription_estimate.is_none())
        {
            db.execute("INSERT INTO quota_legacy_cutoff VALUES(?1,?2,?3) ON CONFLICT(identity_key,reset_ms)
                        DO UPDATE SET cutoff_ms=min(cutoff_ms,excluded.cutoff_ms)",
                        rusqlite::params![id,reset,at.timestamp_millis()])?;
        }
        if inputs.timeline.estimates.contains_key(&reset) && row.exhausted_at.is_some() {
            row.exhausted_at=db.query_row("SELECT min(cutoff_ms) FROM quota_legacy_cutoff WHERE identity_key=?1 AND reset_ms=?2",
                rusqlite::params![id,reset],|r|r.get::<_,Option<i64>>(0))?.and_then(DateTime::from_timestamp_millis);
        }
    }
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
    let (past_api, api_saved) = split(api_saved);
    let (past_credit, credit_saved) = split(credit_saved);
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
                ));
            }
            raw.subscription_estimate.clone_from(estimate);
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
            let quotas = [QuotaWindow {
                id: "weekly".into(),
                label: "Weekly".into(),
                used_percent: percent,
                resets_at: DateTime::from_timestamp_millis(live.reset_ms),
                period_seconds: 604800,
                format: Default::default(),
                used_value: None,
                limit_value: None,
                unit: None,
                estimated: false,
                source_note: None,
            }];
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
            let quota = QuotaWindow {
                id: "weekly".into(),
                label: "Weekly".into(),
                used_percent: p,
                resets_at: DateTime::from_timestamp_millis(reset),
                period_seconds: 604800,
                format: Default::default(),
                used_value: None,
                limit_value: None,
                unit: None,
                estimated: false,
                source_note: None,
            };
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
                    assert_eq!(estimate.weekly_credits, None);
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

    enum Late {
        PiThenImage,
        Pending,
        Contradiction,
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
        let events=[START,START+2*WEEK].into_iter().flat_map(|t|{
            parse_jsonl(&json!({"type":"event_msg","timestamp":at(t+10000),
              "payload":{"type":"token_count","model":"gpt-6-astra",
              "info":{"last_token_usage":{"input_tokens":100,"output_tokens":10,"total_tokens":110}}}}).to_string())
        }).collect::<Vec<_>>();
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
                assert_eq!(limit(&cycles, 2), None);
                assert_eq!(
                    cycle(&cycles, 2)
                        .usage
                        .subscription_estimate
                        .as_ref()
                        .unwrap()
                        .hidden_reason
                        .as_deref(),
                    Some("conflict")
                );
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
                assert_eq!(limit(&cycles, 2), None);
            }
            return;
        }
        let late = pi_dir.join("late.jsonl");
        std::fs::write(&late,json!({"type":"model_usage","id":"late","timestamp":START+12000,"provider":"openai-codex","model":"other","usage":{"input":100}}).to_string()+"\n").unwrap();
        let (revised, shadow, cut) = scan(9, 30000, 0.);
        assert_eq!(cut, None);
        assert_eq!(limit(&revised, 0), None);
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
            assert_eq!(limit(&cycles, 0), None);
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
                scan_codex_with_evidence(storage, homes, Some("one"), Some("account"), None)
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
                            quotas: &[],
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
            assert_eq!(pending.weekly_credits, None);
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
                assert_eq!(estimate.weekly_credits.is_some(), same, "{estimate:?}");
            }
        }
    }
}
