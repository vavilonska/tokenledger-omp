use super::*;
use crate::{
    providers::codex::{client::UsageResponse, mapper},
    storage::{Storage, StorageError},
};
use rusqlite::{params, Connection};
use serde_json::json;

const START: i64 = 1_800_000_000_000;
const RESET: i64 = START + WEEK;
fn sample(seconds: i64, percent: f64) -> Point {
    Point {
        at_ms: START + seconds * 1000,
        reset_ms: RESET,
        percent,
    }
}
fn empty() -> Evidence {
    Evidence {
        complete: true,
        ..Default::default()
    }
}
fn db() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    initialize(&db).unwrap();
    db
}
fn run(db: &Connection, live: Point, aux: &Evidence) -> Timeline {
    observe(
        db,
        "one",
        Scan {
            now: live.at_ms,
            live: &[live],
            codex: aux,
            omp: &empty(),
            pi: &empty(),
        },
    )
    .unwrap()
}
fn deduction(db: &Connection) -> f64 {
    db.query_row(
        "SELECT coalesce(sum(shadow_pp),0) FROM quota_steps WHERE identity_key='one'",
        [],
        |r| r.get(0),
    )
    .unwrap()
}
#[test]
fn history_cannot_replace_the_live_account_or_override_disputed_progress() {
    let read = |points: Vec<Point>, live: Point, pi: Evidence| {
        let db = db();
        let omp = Evidence { points, ..empty() };
        let native = Evidence {
            activity: vec![(START - 1, i64::MAX)],
            ..empty()
        };
        let t = observe(
            &db,
            "one",
            Scan {
                now: live.at_ms,
                live: &[live],
                codex: &native,
                omp: &omp,
                pi: &pi,
            },
        )
        .unwrap();
        assert_eq!(t.estimates[&RESET].external, None);
        t.estimates[&RESET].reference
    };
    let zero = sample(0, 0.);
    let mark = sample(180, 10.);
    let current = sample(210, 10.);
    assert!(read(vec![zero, mark], current, empty()));
    // 1-second reset jitter is clustered into the same week, not treated as a conflict.
    assert!(read(
        vec![
            Point {
                reset_ms: RESET + 1000,
                ..zero
            },
            mark,
        ],
        current,
        empty(),
    ));
    // Early-week non-zero start (<=5%) also qualifies for a local-records reference.
    assert!(read(vec![sample(0, 2.), mark], current, empty()));
    // Genuine cold start (>5% with no earlier observations) or major drops (>2pp) stay blocked.
    for points in [
        vec![mark],
        vec![zero, sample(120, 15.), mark],
        vec![zero, sample(180, 5.), mark],
    ] {
        assert!(!read(points, current, empty()));
    }
}

#[test]
fn recorded_interval_survives_cursor_advance_but_not_a_missing_live_endpoint() {
    let db = db();
    let receipts = Evidence {
        points: vec![sample(0, 0.), sample(100, 5.)],
        ..empty()
    };
    let live = sample(120, 5.);
    let replay = |now, live: &[Point], omp: &Evidence| {
        observe(
            &db,
            "one",
            Scan {
                now,
                live,
                codex: &Evidence::default(),
                omp,
                pi: &empty(),
            },
        )
        .unwrap()
    };
    let first = replay(live.at_ms, &[live], &receipts);
    assert!(first.estimates[&RESET].reference);
    let missing = replay(live.at_ms + 1000, &[], &empty());
    assert!(!missing.estimates[&RESET].reference);
    let next = Point {
        at_ms: RESET + 10_000,
        reset_ms: RESET + WEEK,
        percent: 0.,
    };
    let closed = replay(next.at_ms, &[next], &empty());
    assert!(closed.estimates[&RESET].reference);
    assert!(!closed.estimates[&next.reset_ms].reference);
}

#[test]
fn requires_absolute_main_week_and_uncached_account_scoped_receipt() {
    let at = DateTime::from_timestamp_millis(START).unwrap();
    let weekly = json!({"used_percent":0,"reset_at":RESET/1000,"limit_window_seconds":604800});
    let mut response = UsageResponse {
        status: reqwest::StatusCode::OK,
        headers: Default::default(),
        body: json!({
            "account_id":"one","rate_limit":{"primary_window":weekly,"secondary_window":{"used_percent":60,"limit_window_seconds":18000,"reset_at":RESET/1000}},
            "additional_rate_limits":[{"limit_name":"spark","rate_limit":{"primary_window":weekly}}],
            "spend_control":{"individual_limit":{"used":100,"limit":100,"reset_at":RESET/1000}}
        }),
    };
    let get = |r: &UsageResponse| mapper::observed_week(r, at, Some("one"));
    assert_eq!(get(&response), [sample(0, 0.0)]);
    assert!(mapper::observed_week(&response, at, Some("two")).is_empty());
    assert!(mapper::observed_week(&response, at, None).is_empty());
    response.headers.insert("age".into(), "1".into());
    assert!(get(&response).is_empty());
    response.headers.clear();
    for field in ["used_percent", "limit_window_seconds", "reset_at"] {
        response.body["rate_limit"]["primary_window"] = weekly.clone();
        response.body["rate_limit"]["primary_window"][field] = serde_json::Value::Null;
        assert!(get(&response).is_empty());
    }
}

#[test]
fn independent_credit_gate_and_exact_five_point_boundary() {
    for (p, e, expected) in [
        (10., 5., Some(500.)),
        (9.999, 5., None),
        (101., 1., None),
        (5., 6., None),
        (0., 0., None),
        (40., 0., Some(62.5)),
    ] {
        let assessment = Assessment {
            cutoff: START,
            external: Some(e),
            reason: None,
            interval_start: None,
            reference: false,
        };
        let estimate = |cost, complete, conflict| {
            project(
                cost,
                Some(p),
                complete,
                Some(&assessment),
                START,
                conflict,
                None,
            )
        };
        let value = estimate(Some(1.), true, false);
        assert_eq!(value.weekly_credits, expected);
        assert_eq!(value.local_credits, Some(25.));
        assert_eq!(value.shared_used_percent, Some(p));
        assert_eq!(estimate(Some(0.), true, false).weekly_credits, None);
        assert_eq!(estimate(Some(1.), false, false).weekly_credits, None);
        assert_eq!(estimate(Some(1.), true, true).weekly_credits, None);
    }
    let old = project(Some(1.), Some(40.), true, None, START, false, None);
    assert_eq!(
        (
            old.suspected_external_pp,
            old.denominator_percent,
            old.weekly_credits
        ),
        (None, None, None)
    );
}

#[test]
fn cold_start_fall_and_rebound_never_double_deduct_or_edit_raw_percent() {
    let db = db();
    // 1pp wobble (12% -> 11%) is tolerated; a major drop (>2pp, 12% -> 9%) triggers conflict.
    for (i, p) in [10., 12., 11., 12., 9., 12.].into_iter().enumerate() {
        let t = run(&db, sample(i as i64 * 300, p), &empty());
        assert_eq!(t.anchors[0].used_percent, p);
        let state = &t.estimates[&RESET];
        assert_eq!(state.external, None);
        assert_eq!(state.interval_start, None);
        assert_eq!(
            state.reason,
            Some(if i < 4 { "coldStart" } else { "conflict" })
        );
    }
    assert_eq!(deduction(&db), 2.);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM quota_observations WHERE used_percent=9",
            [],
            |r| r.get::<_, i32>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn cold_interval_restarts_after_an_unattributed_jump_without_reusing_its_cost() {
    let db = db();
    run(&db, sample(0, 21.), &empty());
    let first = run(&db, sample(60, 26.), &empty());
    assert_eq!(first.estimates[&RESET].interval_start, None);
    let mut local = empty();
    local.activity.push((START + 90000, START + 90000));
    let next = run(&db, sample(120, 31.), &local);
    let state = &next.estimates[&RESET];
    assert_eq!(state.interval_start, Some(sample(60, 26.)));
    assert_eq!(state.external, None);
    let estimate = |cost, priced, conflict| {
        project(
            Some(20.),
            Some(31.),
            priced,
            Some(state),
            state.cutoff,
            conflict,
            cost,
        )
    };
    let result = estimate(Some(2.), true, false);
    assert_eq!(result.weekly_credits, Some(1000.));
    assert_eq!(result.local_credits, Some(500.));
    assert_eq!(result.denominator_percent, None);
    assert_eq!(result.suspected_external_pp, None);
    assert_eq!(result.interval.unwrap().local_credits, 50.);
    for blocked in [
        estimate(Some(0.), true, false),
        estimate(None, false, false),
        estimate(Some(2.), true, true),
    ] {
        assert_eq!(blocked.interval, None);
        assert_eq!(blocked.weekly_credits, None);
        assert!(blocked.hidden_reason.is_some());
    }

    // A late contradictory observation revokes the derived estimate.
    local.points.push(sample(100, 38.));
    let revised = run(&db, sample(135, 31.), &local);
    assert_eq!(revised.estimates[&RESET].interval_start, None);
    assert_eq!(revised.estimates[&RESET].reason, Some("conflict"));
}

#[test]
fn pi_activity_only_allows_a_later_independent_interval() {
    let db = db();
    let mut pi = empty();
    pi.activity.push((START + 5000, START + 7000));
    let mut local = empty();
    let poll = |t, p, pi: &Evidence, local: &Evidence| {
        let point = sample(t, p);
        observe(
            &db,
            "one",
            Scan {
                now: point.at_ms,
                live: &[point],
                codex: local,
                omp: &empty(),
                pi,
            },
        )
        .unwrap()
        .estimates[&RESET]
            .interval_start
    };
    poll(10, 20., &pi, &local);
    local.activity.push((START + 15000, START + 15000));
    assert_eq!(poll(20, 25., &pi, &local), Some(sample(10, 20.)));
    pi.activity.push((START + 22000, START + 24000));
    assert_eq!(poll(30, 30., &pi, &local), None);
    local.activity.push((START + 35000, START + 35000));
    assert_eq!(poll(40, 35., &pi, &local), Some(sample(30, 30.)));
}

#[test]
fn cold_interval_does_not_span_an_outage_or_an_in_flight_baseline() {
    let db = db();
    run(&db, sample(0, 10.), &empty());
    let mut local = empty();
    for (second, percent) in [(900, 16.), (1200, 17.), (1500, 18.)] {
        let at = sample(second - 1, 0.).at_ms;
        local.activity.push((at, at));
        let t = run(&db, sample(second, percent), &local);
        assert_eq!(t.estimates[&RESET].interval_start, None);
    }
    let at = sample(1600, 0.).at_ms;
    local.activity.push((at, at));
    let t = run(&db, sample(1800, 23.), &local);
    assert_eq!(t.estimates[&RESET].interval_start, Some(sample(1500, 18.)));
    local.activity.push((START + 1499000, START + 1501000));
    let t = run(&db, sample(1815, 23.), &local);
    assert_eq!(t.estimates[&RESET].interval_start, None);
    local.activity.push((START + 1830000, START + 1830000));
    let t = run(&db, sample(1845, 28.), &local);
    assert_eq!(t.estimates[&RESET].interval_start, Some(sample(1800, 23.)));
}

#[test]
fn maturity_requires_all_sources_and_both_closed_guard_edges() {
    for activity in [None, Some(0), Some(1500), Some(900)] {
        let db = db();
        let mut source = empty();
        if let Some(t) = activity {
            let at = sample(t, 0.).at_ms;
            source.activity.push((at, at));
        }
        run(&db, sample(600, 0.), &empty());
        run(&db, sample(900, 8.), &empty());
        let incomplete = Evidence::default();
        for failed in 0..3 {
            let ok = empty();
            let mut sources = [&source, &ok, &ok];
            sources[failed] = &incomplete;
            let live = sample(1500, 8.);
            let timeline = observe(
                &db,
                "one",
                Scan {
                    now: live.at_ms,
                    live: &[live],
                    codex: sources[0],
                    omp: sources[1],
                    pi: sources[2],
                },
            )
            .unwrap();
            assert_eq!(timeline.estimates[&RESET].external, None);
            assert_eq!(deduction(&db), 0.);
        }
        let timeline = run(&db, sample(1501, 8.), &source);
        assert_eq!(deduction(&db), 0.);
        assert!(timeline.estimates[&RESET].external.is_none());
        let fresh = db_for_continuous_test(&source);
        assert_eq!(deduction(&fresh), if activity.is_none() { 8. } else { 0. });
    }
}

fn db_for_continuous_test(source: &Evidence) -> Connection {
    let db = db();
    for (second, percent) in [(600, 0.), (900, 8.), (1200, 8.), (1500, 8.)] {
        // Deliver evidence only once its source timestamp is reachable.
        let live = sample(second, percent);
        let arrived = source.activity.iter().all(|&(_, end)| end <= live.at_ms);
        let idle = empty();
        run(&db, live, if arrived { source } else { &idle });
    }
    db
}

#[test]
fn wake_then_local_is_mixed_and_late_activity_revokes_shadow() {
    let db = db();
    run(&db, sample(0, 0.), &empty());
    run(&db, sample(3600, 10.), &empty());
    run(&db, sample(4200, 10.), &empty());
    assert_eq!(deduction(&db), 0.);
    let mut source = empty();
    source.activity.push((START + 3599000, i64::MAX));
    let timeline = run(&db, sample(4215, 10.), &source);
    // Strict exclusive attribution is withheld (external=None), while the
    // clearly labelled local-records reference remains available.
    assert_eq!(timeline.estimates[&RESET].external, None);
    assert!(timeline.estimates[&RESET].reference);
    assert_eq!(deduction(&db), 0.);
    let mut quiet = empty();
    let continuous = db_for_continuous_test(&quiet);
    assert_eq!(deduction(&continuous), 8.);
    quiet.activity.push((START + 800000, START + 810000));
    run(&continuous, sample(1515, 8.), &quiet);
    assert_eq!(deduction(&continuous), 0.);
}

#[test]
fn auxiliary_needs_shared_endpoints_and_conflict_invalidates_overlapping_step() {
    let db = db();
    let mut source = empty();
    source.points = vec![sample(0, 0.)];
    run(&db, sample(0, 0.), &source);
    source.activity.push((START + 3550000, START + 3550000));
    source.points.push(sample(1800, 3.));
    run(&db, sample(3600, 8.), &source);
    run(&db, sample(3900, 8.), &source);
    run(&db, sample(4200, 8.), &source);
    assert_eq!(deduction(&db), 0.);
    source.points.extend(
        (300..=3300)
            .step_by(300)
            .map(|t| sample(t, if t < 1800 { 0. } else { 3. })),
    );
    source.points.extend([sample(3400, 3.), sample(3600, 8.)]);
    source.points.sort_by_key(|p| p.at_ms);
    source.points.dedup();
    let live = sample(4400, 8.);
    observe(
        &db,
        "one",
        Scan {
            now: live.at_ms,
            live: &[live],
            codex: &source,
            omp: &source,
            pi: &empty(),
        },
    )
    .unwrap();
    assert_eq!(deduction(&db), 3.);
    // Same-timestamp disagreement > 2pp (3% vs 6%) triggers conflict and zeroes shadow.
    source.points.push(sample(1800, 6.));
    let t = run(&db, sample(4500, 8.), &source);
    assert_eq!(t.estimates[&RESET].reason, Some("conflict"));
    assert_eq!(deduction(&db), 0.);
}

#[test]
fn platforms_keep_boundaries_and_late_conflicts_split_without_replay_inflation() {
    let db = db();
    let mut source = empty();
    source.points = vec![
        sample(0, 1.),
        sample(15, 1.),
        sample(30, 1.),
        sample(900, 1.),
    ];
    for _ in 0..2 {
        run(&db, sample(910, 1.), &source);
    }
    let counts = || {
        db.prepare("SELECT sample_count FROM quota_plateaus WHERE source='codex_jsonl' ORDER BY first_seen").unwrap().query_map([],|r|r.get::<_,i64>(0)).unwrap().collect::<Result<Vec<_>,_>>().unwrap()
    };
    assert_eq!(counts(), [3, 1]);
    source.points.push(sample(20, 2.));
    run(&db, sample(930, 1.), &source);
    assert_eq!(counts(), [2, 1, 1, 1]);
    assert_eq!(
        db.query_row(
            "SELECT received_ms FROM quota_observations WHERE event_ms=?1",
            [START],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        START + 910000
    );
}

#[test]
fn same_bucket_banked_reset_needs_confirmation_and_keeps_first_exhaustion() {
    let db = db();
    run(&db, sample(0, 0.), &empty());
    run(&db, sample(15, 100.), &empty());
    let mut source = empty();
    source.points.push(sample(12, 100.));
    let t = run(&db, sample(25, 100.), &source);
    assert_eq!(
        t.anchors[0].exhausted_at.unwrap().timestamp_millis(),
        START + 12000
    );
    // Strict attribution stays None at exhaustionBoundary, while local-records fallback applies.
    assert_eq!(t.estimates[&RESET].external, None);
    assert!(t.estimates[&RESET].reference);
    let new = |t| Point {
        reset_ms: RESET + 30000,
        ..sample(t, 0.)
    };
    assert_eq!(run(&db, new(31), &source).current_reset, None);
    let confirmed = run(&db, new(46), &source);
    assert_eq!(confirmed.anchors.len(), 2);
    assert_eq!(confirmed.anchors[1].exhausted_at, None);
    assert_eq!(confirmed.current_reset, Some(RESET + 30000));
    let other = observe(
        &db,
        "other",
        Scan {
            now: new(46).at_ms,
            live: &[new(46)],
            codex: &empty(),
            omp: &empty(),
            pi: &empty(),
        },
    )
    .unwrap();
    assert_eq!(other.anchors.len(), 1);
}

#[test]
fn failed_derived_write_cannot_advance_sampling_or_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let store = Storage::open(&dir.path().join("ledger.db")).unwrap();
    let failure: Result<(), StorageError> = store.codex_refresh(|db| {
        run(db, sample(0, 0.), &empty());
        db.execute(
            "INSERT INTO quota_steps(identity_key) VALUES(?1)",
            params!["one"],
        )?;
        Ok(())
    });
    assert!(failure.is_err());
    store.codex_refresh(|db|{
        let n:i64=db.query_row("SELECT (SELECT count(*) FROM quota_observations)+(SELECT count(*) FROM quota_coverage)",[],|r|r.get(0))?;
        assert_eq!(n,0);
        Ok(())
    }).unwrap();
}

#[test]
fn crossed_cutoff_unbracketed_conflict_and_drift_are_not_proof_of_local_share() {
    let db = db();
    run(&db, sample(0, 0.), &empty());
    let mut source = empty();
    source
        .activity
        .extend([(START + 50000, START + 50000), (START + 200000, i64::MAX)]);
    let t = run(&db, sample(300, 10.), &source);
    assert_eq!(t.estimates[&RESET].external, None);
    source.activity.pop();
    // 1-second reset drift is absorbed into the active cycle without conflict.
    let small_jitter = Point {
        reset_ms: RESET - 1000,
        ..sample(301, 10.)
    };
    let jittered = run(&db, small_jitter, &source);
    assert_eq!(jittered.current_reset, Some(RESET));
    assert_eq!(jittered.anchors.len(), 1);
    assert_ne!(jittered.estimates[&RESET].reason, Some("conflict"));
    // Large unconfirmed reset shift (> 15s) does not replace current_reset.
    let big_drift = Point {
        reset_ms: RESET - 30_000,
        ..sample(305, 10.)
    };
    assert_eq!(run(&db, big_drift, &source).current_reset, None);
    let repaired = run(&db, sample(315, 10.), &source);
    assert_eq!(repaired.current_reset, Some(RESET));
    assert_eq!(repaired.anchors.len(), 1);
    // Genuine >2pp drop (14% -> 10%) still triggers conflict.
    source.points.push(sample(100, 14.));
    let t = run(&db, sample(1200, 10.), &source);
    assert_eq!(t.estimates[&RESET].reason, Some("conflict"));
    assert_eq!(deduction(&db), 0.);
}

#[test]
fn a_later_auxiliary_exhaustion_never_projects_the_previous_server_fraction() {
    let db = db();
    run(&db, sample(0, 0.), &empty());
    let mut source = empty();
    source.activity.push((START + 50000, START + 50000));
    run(&db, sample(300, 10.), &source);
    source.points.push(sample(400, 100.));
    let next = Point {
        at_ms: RESET,
        reset_ms: RESET + WEEK,
        percent: 0.,
    };
    let t = run(&db, next, &source);
    assert_eq!(t.estimates[&RESET].reason, Some("exhaustionBoundary"));
    assert_eq!(t.estimates[&RESET].external, None);
}

#[test]
fn a_single_unchanged_echo_needs_an_independent_zero_and_a_timely_return() {
    let next = |t, p| Point {
        reset_ms: RESET + 900_000,
        ..sample(t, p)
    };
    for (echo, corroborated, returned, accepted) in [
        (sample(1248, 76.), true, 1562, true),
        (sample(1248, 77.), true, 1562, false),
        (sample(1248, 76.), false, 1562, false),
        (sample(1248, 76.), true, 1580, false),
        (sample(1501, 76.), true, 1562, false),
    ] {
        let db = db();
        let mut logs = empty();
        run(&db, sample(0, 0.), &logs);
        run(&db, sample(620, 76.), &logs);
        if corroborated {
            logs.points.push(next(911, 0.));
        }
        run(&db, next(934, 0.), &logs);
        // Establish the new generation even for the no-independent-log control.
        run(&db, next(949, 0.), &logs);
        assert_eq!(run(&db, echo, &logs).current_reset, None);
        let t = run(&db, next(returned, 21.), &logs);
        assert_eq!(t.current_reset, Some(RESET + 900_000));
        assert_eq!(t.estimates[&RESET].cutoff, sample(620, 76.).at_ms);
        for estimate in t.estimates.values() {
            assert_eq!(estimate.reason == Some("conflict"), !accepted);
        }
        if accepted {
            assert!(t.estimates[&(RESET + 900_000)].reference);
            run(&db, sample(1570, 76.), &logs);
            let repeated = run(&db, next(1600, 21.), &logs);
            assert!(repeated
                .estimates
                .values()
                .all(|s| s.reason == Some("conflict")));
        }
    }
}

#[test]
fn delayed_switch_requires_a_confirmed_week_and_an_ordered_unchanged_tail() {
    let new = |t, p| Point {
        reset_ms: RESET + 900_000,
        ..sample(t, p)
    };
    for (at, percent, conflict) in [
        (1_499, 85., false),
        (1_499, 86., true),
        (1_500, 85., true),
        (1_510, 85., true),
    ] {
        let db = db();
        let mut omp = empty();
        let poll = |live: Point, omp: &Evidence| {
            observe(
                &db,
                "one",
                Scan {
                    now: live.at_ms,
                    live: &[live],
                    codex: &empty(),
                    omp,
                    pi: &empty(),
                },
            )
            .unwrap()
        };
        poll(sample(600, 85.), &omp);
        poll(sample(900, 85.), &omp);
        poll(sample(1_200, 85.), &omp);
        // One lower server reading is still just an unconfirmed drift.
        let tentative = poll(new(1_600, 1.), &omp);
        assert_eq!(tentative.current_reset, None);
        assert_eq!(tentative.anchors.len(), 1);
        assert_eq!(tentative.estimates[&RESET].reason, Some("conflict"));

        // A return between the OMP zero and first wham is not ordered lag.
        omp.points.extend([sample(at, percent), new(1_500, 0.)]);
        let t = poll(new(1_900, 5.), &omp);
        assert_eq!(t.current_reset, Some(new(1_900, 5.).reset_ms));
        assert_eq!(t.estimates[&RESET].cutoff, sample(600, 85.).at_ms);
        assert_eq!(t.estimates.len(), 2);
        for state in t.estimates.values() {
            assert_eq!(state.reason == Some("conflict"), conflict);
        }
        // A genuine drop in the new generation still vetoes its projection.
        let dropped = poll(new(2_200, 1.), &omp);
        assert_eq!(
            dropped.estimates[&(RESET + 900_000)].reason,
            Some("conflict")
        );
    }
}

#[test]
fn delayed_polls_cannot_hide_a_native_return_or_a_drop_across_the_cut() {
    let new = |t, p| Point {
        reset_ms: RESET + 900_000,
        ..sample(t, p)
    };
    for points in [
        vec![Point {
            reset_ms: RESET + 901_000,
            ..sample(1_000, 0.)
        }],
        vec![sample(800, 90.), sample(1_000, 85.)],
    ] {
        let db = db();
        let logs = Evidence { points, ..empty() };
        run(&db, sample(600, 85.), &empty());
        run(&db, sample(1_200, 85.), &logs);
        run(&db, new(1_600, 1.), &logs);
        let result = run(&db, new(1_900, 5.), &logs);
        assert_eq!(result.estimates.len(), 2);
        assert!(result
            .estimates
            .values()
            .all(|estimate| estimate.reason == Some("conflict")));
    }
}

#[test]
fn idle_deadlines_do_not_dispute_exhaustion_or_replace_a_fixed_zero() {
    let db = db();
    let mut omp = empty();
    let poll = |live: Point, omp: &Evidence| {
        observe(
            &db,
            "one",
            Scan {
                now: live.at_ms,
                live: &[live],
                codex: &empty(),
                omp,
                pi: &empty(),
            },
        )
        .unwrap()
    };
    poll(sample(0, 0.), &omp);
    poll(sample(60, 100.), &omp);
    let zero = |start: i64, at| Point {
        reset_ms: RESET + start * 1000,
        ..sample(at, 0.)
    };
    for (at, offset) in [(360, 0), (672, 4), (987, 15)] {
        if offset > 0 {
            omp.points.push(zero(at - offset, at - offset));
        }
        let t = poll(zero(at, at), &omp);
        assert_eq!(t.anchors.len(), 1);
        assert_ne!(t.estimates[&RESET].reason, Some("conflict"));
        assert_eq!(t.estimates[&RESET].cutoff, sample(60, 100.).at_ms);
    }
    omp.points.push(zero(1200, 1200));
    let fixed = poll(zero(1201, 1290), &omp);
    assert_eq!(fixed.anchors.len(), 2);
    assert_eq!(fixed.current_reset, Some(RESET + 1_201_000));
    assert_eq!(fixed.anchors[1].used_percent, 0.);
}

#[test]
fn returned_generation_after_banked_reset_is_not_a_new_endpoint_even_after_reopen() {
    let d = tempfile::tempdir().unwrap();
    let file = d.path().join("journal.db");
    let reopen = || {
        let db = Connection::open(&file).unwrap();
        initialize(&db).unwrap();
        db
    };
    let b = |t, p| Point {
        reset_ms: RESET + 30000,
        ..sample(t, p)
    };
    for point in [sample(0, 0.), sample(15, 6.), b(35, 0.), b(45, 8.)] {
        run(&reopen(), point, &empty());
    }
    for point in [sample(60, 50.), sample(75, 60.)] {
        let db = reopen();
        let t = run(&db, point, &empty());
        assert_eq!(t.current_reset, None);
        assert_eq!(
            t.anchors.iter().map(|a| a.used_percent).collect::<Vec<_>>(),
            [6., 8.]
        );
        assert!(t
            .estimates
            .values()
            .all(|s| s.external.is_none() && s.reason == Some("conflict")));
        assert_eq!(deduction(&db), 0.);
    }
    // A banked generation can also arrive late, after both A observations.
    let late = db();
    for p in [sample(0, 0.), sample(15, 6.), sample(60, 50.)] {
        run(&late, p, &empty());
    }
    let omp = Evidence {
        points: vec![b(35, 0.), b(45, 8.)],
        ..empty()
    };
    let t = observe(
        &late,
        "one",
        Scan {
            now: sample(75, 60.).at_ms,
            live: &[sample(75, 60.)],
            codex: &empty(),
            omp: &omp,
            pi: &empty(),
        },
    )
    .unwrap();
    assert_eq!(t.anchors.len(), 2);
    assert_eq!(t.estimates[&RESET].cutoff, START + 15000);
    assert!(t.estimates.values().all(|s| s.external.is_none()));
}

#[test]
fn consumption_after_first_trusted_hundred_cannot_explain_the_last_jump() {
    let db = db();
    let mut evidence = empty();
    run(&db, sample(0, 0.), &evidence);
    evidence.activity.push((START + 10000, START + 10000));
    run(&db, sample(15, 6.), &evidence);
    evidence.points.push(sample(20, 100.));
    evidence.activity.push((START + 25000, START + 25000));
    let t = run(&db, sample(30, 100.), &evidence);
    assert_eq!(t.estimates[&RESET].cutoff, START + 20000);
    assert_eq!(t.estimates[&RESET].external, None);
    assert!(t.estimates[&RESET].reference);
    evidence.points.push(sample(20, 6.));
    let repaired = run(&db, sample(45, 100.), &evidence);
    assert_eq!(
        repaired.anchors[0].exhausted_at.unwrap().timestamp_millis(),
        START + 30000
    );
    assert_eq!(repaired.estimates[&RESET].reason, Some("conflict"));
}

#[test]
fn late_overlapping_generation_splits_flat_runs_and_pauses_local_projection() {
    for source in ["omp_history", "codex_jsonl"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.db");
        let open = || {
            let db = Connection::open(&path).unwrap();
            initialize(&db).unwrap();
            db
        };
        let mut activity = empty();
        let db = open();
        for (t, p) in [(0, 0.), (15, 6.), (32, 6.), (50, 6.), (60, 12.)] {
            if t == 15 || t == 60 {
                let at = sample(t - 5, 0.).at_ms;
                activity.activity.push((at, at));
            }
            let timeline = run(&db, sample(t, p), &activity);
            if t == 60 {
                assert_eq!(timeline.estimates[&RESET].external, Some(0.));
            }
        }
        let counts = |db: &Connection| {
            db.prepare("SELECT sample_count FROM quota_plateaus WHERE source='wham' AND used_percent=6 ORDER BY first_seen")
            .unwrap().query_map([],|r|r.get::<_,i64>(0)).unwrap().collect::<Result<Vec<_>,_>>().unwrap()
        };
        assert_eq!(counts(&db), [3]);
        drop(db);
        for t in [75, 90] {
            let db = open();
            let mut codex = activity.clone();
            let mut omp = empty();
            if t == 75 {
                let target = if source == "omp_history" {
                    &mut omp
                } else {
                    &mut codex
                };
                target
                    .points
                    .extend([(35, 0.), (45, 8.)].map(|(s, p)| Point {
                        reset_ms: RESET + 30000,
                        ..sample(s, p)
                    }));
            }
            let live = sample(t, 12.);
            let result = observe(
                &db,
                "one",
                Scan {
                    now: live.at_ms,
                    live: &[live],
                    codex: &codex,
                    omp: &omp,
                    pi: &empty(),
                },
            )
            .unwrap();
            assert_eq!(counts(&db), [2, 1]);
            assert_eq!(result.estimates[&RESET].reason, Some("conflict"));
            assert_eq!(result.estimates[&RESET].external, None);
            assert_eq!(deduction(&db), 0.);
        }
    }
}

#[test]
fn missing_local_input_in_previous_week_still_vetoes_the_closed_guard() {
    let db = db();
    let old = Point {
        at_ms: START - 15000,
        reset_ms: START,
        percent: 60.,
    };
    run(&db, old, &Evidence::default());
    for (t, p) in [(0, 0.), (300, 8.), (600, 8.), (900, 8.)] {
        let timeline = run(&db, sample(t, p), &empty());
        if t == 900 {
            assert_eq!(timeline.estimates[&RESET].external, None);
            assert!(timeline.estimates[&RESET].reference);
            assert_eq!(deduction(&db), 0.);
        }
    }
}

#[test]
fn late_cross_source_disagreement_splits_a_server_plateau_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("observations.db");
    let open = || {
        let db = Connection::open(&path).unwrap();
        initialize(&db).unwrap();
        db
    };
    let spans = |db: &Connection| {
        db.prepare(
        "SELECT first_seen,last_seen,sample_count FROM quota_plateaus WHERE source='wham' AND identity_key='one' ORDER BY first_seen"
    ).unwrap().query_map([],|r|Ok((r.get::<_,i64>(0)?-START,r.get::<_,i64>(1)?-START,r.get::<_,i64>(2)?)))
        .unwrap().collect::<Result<Vec<_>,_>>().unwrap()
    };
    let db = open();
    run(&db, sample(0, 6.), &empty());
    let matched = Evidence {
        points: vec![sample(15, 6.)],
        ..empty()
    };
    run(&db, sample(30, 6.), &matched);
    assert_eq!(spans(&db), [(0, 30000, 2)]);
    drop(db);
    for t in [45, 60] {
        let db = open();
        let live = sample(t, 6.);
        let disagreement = Evidence {
            points: vec![sample(15, 8.)],
            ..empty()
        };
        observe(
            &db,
            "one",
            Scan {
                now: live.at_ms,
                live: &[live],
                codex: &matched,
                omp: &disagreement,
                pi: &empty(),
            },
        )
        .unwrap();
        assert_eq!(spans(&db), [(0, 0, 1), (30000, t * 1000, t / 15 - 1)]);
        assert_eq!(deduction(&db), 0.);
    }
}

#[test]
fn fractional_roundoff_is_neither_a_jump_nor_a_platform_or_bridge_conflict() {
    let db = db();
    let noisy = 0.07_f64 * 100.;
    let mut omp = empty();
    let poll = |second, p, omp: &Evidence| {
        let live = sample(second, p);
        let mut native = empty();
        if second >= 15 {
            native.activity.push((START + 10000, START + 10000));
        }
        observe(
            &db,
            "one",
            Scan {
                now: live.at_ms,
                live: &[live],
                codex: &native,
                omp,
                pi: &empty(),
            },
        )
        .unwrap()
    };
    poll(0, 0., &omp);
    omp.points.push(sample(15, noisy));
    poll(15, 7., &omp);
    // Same source interval, both endpoints matched and one interior reading.
    omp.points.extend([sample(30, noisy), sample(45, noisy)]);
    let first = poll(45, 7., &omp);
    assert_eq!(first.estimates[&RESET].external, Some(0.));
    // A real trace can also bridge an otherwise unobserved polling gap.
    omp.points.extend([sample(345, noisy), sample(645, noisy)]);
    let bridged = poll(645, 7., &omp);
    assert_eq!(bridged.estimates[&RESET].external, Some(0.));
    let span: (i64, i64, i64) = db
        .query_row(
            "SELECT first_seen,last_seen,max(conflict) FROM quota_plateaus
        WHERE source='wham' AND first_seen=?1",
            [START + 15000],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(span, (START + 15000, START + 45000, 0));
    assert_eq!(deduction(&db), 0.);
}

#[test]
fn conflicting_proof_replays_its_guard_without_a_change_in_activity_times() {
    for source in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proof.db");
        let open = || {
            let db = Connection::open(&path).unwrap();
            initialize(&db).unwrap();
            db
        };
        let db = open();
        for (t, p) in [(600, 0.), (900, 8.), (1200, 8.), (1500, 8.)] {
            run(&db, sample(t, p), &empty());
        }
        assert_eq!(deduction(&db), 8.);
        drop(db);
        for second in [1515, 1530, 1545] {
            let db = open();
            let mut logs = [empty(), empty(), empty()];
            if second < 1545 {
                logs[source].conflicts.push((START, START));
            }
            let live = sample(second, 8.);
            let t = observe(
                &db,
                "one",
                Scan {
                    now: live.at_ms,
                    live: &[live],
                    codex: &logs[0],
                    omp: &logs[1],
                    pi: &logs[2],
                },
            )
            .unwrap();
            assert_eq!(deduction(&db), 0.);
            // Log-proof disputes veto silent external deductions without
            // falsely reporting a quota reading conflict.
            assert_eq!(t.estimates[&RESET].external, None);
            assert_ne!(t.estimates[&RESET].reason, Some("conflict"));
            let n: i64 = db
                .query_row("SELECT count(*) FROM quota_vetoes", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 1);
        }
    }
}
