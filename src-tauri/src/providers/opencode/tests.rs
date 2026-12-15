use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use chrono::{TimeZone, Utc};
use rusqlite::{params, Connection};
use tempfile::tempdir;

use crate::{
    models::{MetricSection, ProviderErrorKind},
    pricing::{ModelPricing, ModelRates, PricingCatalog, PricingStore, PricingSupplement},
    providers::UsageProvider,
};

use super::{
    client::OpenCodeClient, database::has_hosted_usage, definition, paths::OpenCodePaths,
    scanner::OpenCodeUsageScanner, OpenCodeError, OpenCodeProvider,
};

fn now() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 7, 18, 12, 0, 0).unwrap()
}

fn timestamp() -> i64 {
    Utc.with_ymd_and_hms(2026, 7, 18, 10, 0, 0)
        .unwrap()
        .timestamp_millis()
}

fn pricing() -> ModelPricing {
    pricing_with_rates(1.0, 2.0)
}

fn pricing_with_rates(input: f64, output: f64) -> ModelPricing {
    ModelPricing::new(
        PricingSupplement::default(),
        PricingCatalog {
            entries: HashMap::from([("priced-model".into(), ModelRates::new(input, output))]),
            retrieved_at: None,
        },
        PricingCatalog::default(),
    )
}

fn usage_storage(directory: &Path) -> Arc<crate::storage::Storage> {
    Arc::new(crate::storage::Storage::open(&directory.join("ledger-test.db")).unwrap())
}

fn pricing_store(directory: &Path) -> Arc<PricingStore> {
    Arc::new(PricingStore::new_without_refresh_for_test(directory.join("pricing")).unwrap())
}

fn test_client(url: &str) -> OpenCodeClient {
    OpenCodeClient::for_test(url, Duration::from_secs(1))
}

#[test]
fn missing_go_subscription_is_reported_as_permission() {
    let error: crate::providers::ProviderError = OpenCodeError::GoSubscriptionRequired.into();

    assert_eq!(error.kind(), ProviderErrorKind::Permission);
    assert_eq!(error.to_string(), "OpenCode Go subscription required.");
}

#[test]
fn go_usage_rate_limit_is_reported_as_rate_limited() {
    let error: crate::providers::ProviderError = OpenCodeError::RequestFailed(429).into();

    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
}

#[test]
fn go_usage_server_failure_is_reported_as_network_error() {
    let error: crate::providers::ProviderError = OpenCodeError::RequestFailed(503).into();

    assert_eq!(error.kind(), ProviderErrorKind::Network);
}

fn create_database(path: &Path, with_parts: bool) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection
        .execute("CREATE TABLE session (id TEXT PRIMARY KEY)", [])
        .unwrap();
    connection
        .execute(
            "CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                data TEXT NOT NULL
            )",
            [],
        )
        .unwrap();
    if with_parts {
        connection
            .execute(
                "CREATE TABLE part (
                    id TEXT PRIMARY KEY,
                    message_id TEXT NOT NULL,
                    session_id TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    data TEXT NOT NULL
                )",
                [],
            )
            .unwrap();
    }
    connection
}

fn insert_message(
    connection: &Connection,
    session_id: &str,
    message_id: &str,
    time_created: i64,
    data: &str,
) {
    connection
        .execute(
            "INSERT OR IGNORE INTO session (id) VALUES (?1)",
            [session_id],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO message (id, session_id, time_created, data)
             VALUES (?1, ?2, ?3, ?4)",
            params![message_id, session_id, time_created, data],
        )
        .unwrap();
}

fn create_v2_table(connection: &Connection) {
    connection
        .execute_batch(
            "CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                type TEXT,
                time_created INTEGER,
                data TEXT
            )",
        )
        .unwrap();
}

fn insert_v2_message(
    connection: &Connection,
    session: &str,
    id: &str,
    kind: &str,
    time: i64,
    data: &str,
) {
    connection
        .execute(
            "INSERT INTO session_message (id, session_id, type, time_created, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, session, kind, time, data],
        )
        .unwrap();
}

fn exact_message(provider: &str, model: &str, cost: f64, input: u64, output: u64) -> String {
    serde_json::json!({
        "role": "assistant",
        "providerID": provider,
        "modelID": model,
        "cost": cost,
        "tokens": {
            "total": input + output,
            "input": input,
            "output": output,
            "reasoning": 0,
            "cache": {"read": 0, "write": 0}
        }
    })
    .to_string()
}

fn message_with_total(total: u64) -> serde_json::Value {
    serde_json::json!({
        "role": "assistant",
        "providerID": "opencode",
        "modelID": "priced-model",
        "tokens": {"input": 100, "output": 10, "total": total}
    })
}

fn scan(paths: Vec<PathBuf>) -> super::scanner::OpenCodeUsageScan {
    let ledger_directory = tempdir().unwrap();
    OpenCodeUsageScanner::new(
        OpenCodePaths::for_data_directory(ledger_directory.path().to_path_buf()),
        usage_storage(ledger_directory.path()),
    )
    .scan_paths(paths, now(), &pricing())
    .unwrap()
    .unwrap()
}

#[test]
fn retained_usage_survives_deleted_messages_and_reprices_estimates() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    let connection = create_database(&path, false);
    insert_message(
        &connection,
        "session-retained",
        "message-estimated",
        timestamp(),
        r#"{"role":"assistant","providerID":"opencode","modelID":"priced-model","tokens":{"input":100,"output":10,"total":110}}"#,
    );
    insert_message(
        &connection,
        "session-retained",
        "message-exact",
        timestamp(),
        &exact_message("opencode-go", "priced-model", 0.5, 200, 20),
    );
    let scanner = OpenCodeUsageScanner::for_paths(vec![path.clone()]);
    let initial = scanner
        .scan_paths(vec![path.clone()], now(), &pricing())
        .unwrap()
        .unwrap();
    let initial_period = initial.usage.last_30_days.unwrap();
    assert_eq!(initial_period.tokens, 330);
    assert!((initial_period.estimated_cost_usd.unwrap() - 0.50012).abs() < 1e-9);
    connection
        .execute_batch("DELETE FROM message; DELETE FROM session;")
        .unwrap();
    drop(connection);
    let changed_pricing = pricing_with_rates(2.0, 4.0);
    let retained = scanner
        .scan_paths(vec![path.clone()], now(), &changed_pricing)
        .unwrap()
        .unwrap();
    let period = retained.usage.last_30_days.unwrap();
    assert_eq!(period.tokens, 330);
    assert!((period.estimated_cost_usd.unwrap() - 0.50024).abs() < 1e-9);
    fs::remove_file(&path).unwrap();
    let reopened = OpenCodeUsageScanner::for_paths(vec![path.clone()])
        .scan_paths(vec![path], now(), &changed_pricing)
        .unwrap()
        .unwrap();
    assert_eq!(reopened.usage.last_30_days.unwrap(), period);
}

#[test]
fn scanned_message_totals_and_exact_fees_survive_retention() {
    use serde_json::json;

    let pricing = pricing();
    for (tokens, reported_cost, expected) in [
        (
            json!({"input": 100, "output": 10, "total": 999}),
            None,
            Some((999, None, false, false)),
        ),
        (
            json!({"input": 100, "output": 10, "total": 0}),
            None,
            Some((0, None, false, false)),
        ),
        (
            json!({"input": 100, "output": 10}),
            None,
            Some((110, Some(0.00012), true, true)),
        ),
        (json!({"input": 0, "output": 0, "total": 0}), None, None),
        (
            json!({"input": 100, "output": 10, "total": 999}),
            Some(0.5),
            Some((999, Some(0.5), false, true)),
        ),
        (
            json!({"input": 100, "output": 10, "total": 0}),
            Some(0.5),
            Some((0, Some(0.5), false, true)),
        ),
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("opencode.db");
        let connection = create_database(&path, false);
        let mut message = json!({
            "role": "assistant", "providerID": "opencode", "modelID": "priced-model", "tokens": tokens
        });
        if let Some(cost) = reported_cost {
            message["cost"] = json!(cost);
        }
        insert_message(
            &connection,
            "session",
            "message",
            now().timestamp_millis(),
            &message.to_string(),
        );
        drop(connection);

        let scanner = OpenCodeUsageScanner::for_paths(vec![path.clone()]);
        for paths in [vec![path], Vec::new()] {
            let usage = scanner
                .scan_paths(paths, now(), &pricing)
                .unwrap()
                .unwrap()
                .usage;
            for period in [usage.today, usage.last_30_days] {
                let Some((tokens, cost, estimated, complete)) = expected else {
                    assert!(period.is_none(), "{message}");
                    continue;
                };
                let period = period.unwrap();
                assert_eq!(period.tokens, tokens, "{message}");
                assert_eq!(period.cost_estimated, estimated, "{message}");
                assert_eq!(period.estimate_complete, complete, "{message}");
                match (period.estimated_cost_usd, cost) {
                    (Some(actual), Some(expected)) => {
                        assert!((actual - expected).abs() < 1e-12, "{message}")
                    }
                    (actual, expected) => assert_eq!(actual, expected, "{message}"),
                }
            }
        }
    }
}

#[test]
fn duplicate_message_keeps_exact_fee_after_its_database_is_removed() {
    let directory = tempdir().unwrap();
    let exact_path = directory.path().join("opencode-a.db");
    let weak_path = directory.path().join("opencode-b.db");
    let weak = message_with_total(999);
    let mut exact = weak.clone();
    exact["cost"] = serde_json::json!(0.5);
    for (path, message) in [(&exact_path, exact), (&weak_path, weak)] {
        let connection = create_database(path, false);
        insert_message(
            &connection,
            "session",
            "message",
            now().timestamp_millis(),
            &message.to_string(),
        );
    }

    let pricing = pricing();
    let open = || OpenCodeUsageScanner::for_paths(vec![weak_path.clone()]);
    let assert_exact = |scanner: &OpenCodeUsageScanner| {
        let usage = scanner.scan(now(), &pricing).unwrap().unwrap().usage;
        for period in [usage.today.unwrap(), usage.last_30_days.unwrap()] {
            assert_eq!(period.tokens, 999);
            assert_eq!(period.estimated_cost_usd, Some(0.5));
            assert!(!period.cost_estimated);
            assert!(period.estimate_complete);
        }
    };
    let scanner = open();
    assert_exact(&scanner);
    fs::remove_file(&exact_path).unwrap();
    assert_exact(&scanner);
    drop(scanner);
    assert_exact(&open());
}

#[test]
fn duplicate_step_fee_beats_an_estimate_but_keeps_the_latest_attested_tokens() {
    let directory = tempdir().unwrap();
    let exact_path = directory.path().join("opencode-a.db");
    let weak_path = directory.path().join("opencode-b.db");
    let exact = create_database(&exact_path, true);
    let weak = create_database(&weak_path, false);
    let timestamp = now().timestamp_millis();
    for (connection, total) in [(&exact, 999), (&weak, 110)] {
        insert_message(
            connection,
            "session",
            "message",
            timestamp,
            &message_with_total(total).to_string(),
        );
    }
    exact
        .execute(
            "INSERT INTO part (id, message_id, session_id, time_created, data)
             VALUES ('part', 'message', 'session', ?1, ?2)",
            params![
                timestamp,
                r#"{"type":"step-finish","tokens":{"input":100,"output":10},"cost":0.5}"#
            ],
        )
        .unwrap();
    drop(exact);

    let scanner = OpenCodeUsageScanner::for_paths(vec![weak_path]);
    let pricing = pricing();
    let assert_subtotal = |tokens| {
        let usage = scanner.scan(now(), &pricing).unwrap().unwrap().usage;
        let period = usage.last_30_days.unwrap();
        assert_eq!(period.tokens, tokens);
        assert_eq!(period.estimated_cost_usd, Some(0.5));
        assert!(!period.cost_estimated);
        assert!(!period.estimate_complete);
    };
    assert_subtotal(999);
    fs::remove_file(&exact_path).unwrap();
    weak.execute(
        "UPDATE message SET data = ?1 WHERE id = 'message'",
        [message_with_total(0).to_string()],
    )
    .unwrap();
    assert_subtotal(0);
}

#[test]
fn duplicate_message_does_not_inherit_unrelated_fees_or_old_estimates() {
    for initial_fee in [Some(0.5), None] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("opencode.db");
        let connection = create_database(&path, false);
        let timestamp = now().timestamp_millis();
        let mut initial = message_with_total(110);
        if let Some(fee) = initial_fee {
            initial["cost"] = serde_json::json!(fee);
        }
        insert_message(
            &connection,
            "session",
            "message",
            timestamp,
            &initial.to_string(),
        );

        let scanner = OpenCodeUsageScanner::for_paths(vec![path]);
        let pricing = pricing();
        let period = || {
            scanner
                .scan(now(), &pricing)
                .unwrap()
                .unwrap()
                .usage
                .last_30_days
                .unwrap()
        };
        let before = period();
        assert_eq!(before.cost_estimated, initial_fee.is_none());
        assert!(
            (before.estimated_cost_usd.unwrap() - initial_fee.unwrap_or(0.00012)).abs() < 1e-12
        );

        // A different creation time indicates a different request, even with the same IDs.
        let timestamp = if initial_fee.is_some() {
            timestamp - 1_000
        } else {
            timestamp
        };
        connection
            .execute(
                "UPDATE message SET time_created = ?1, data = ?2 WHERE id = 'message'",
                params![timestamp, message_with_total(999).to_string()],
            )
            .unwrap();
        let after = period();
        assert_eq!(after.tokens, 999);
        assert_eq!(after.estimated_cost_usd, None);
        assert!(!after.estimate_complete);
    }
}

#[test]
fn definition_exposes_the_complete_metric_contract() {
    let definition = definition();
    assert_eq!(definition.id, "opencode");
    assert_eq!(definition.display_name, "OpenCode");
    assert_eq!(
        definition
            .metrics
            .iter()
            .map(|metric| metric.id.as_str())
            .collect::<Vec<_>>(),
        [
            "opencode.session",
            "opencode.weekly",
            "opencode.monthly",
            "opencode.trend",
            "opencode.today",
            "opencode.yesterday",
            "opencode.last30",
        ]
    );
    assert!(definition.metrics[..4]
        .iter()
        .all(|metric| metric.default_section == MetricSection::AlwaysVisible));
    assert!(definition.metrics[4..]
        .iter()
        .all(|metric| metric.default_section == MetricSection::OnDemand));
    assert!(definition
        .metrics
        .iter()
        .all(|metric| !metric.default_pinned));
    assert!(definition.metrics[0].source.session_window());
}

#[test]
fn multiple_databases_are_merged_and_duplicate_messages_count_once() {
    let directory = tempdir().unwrap();
    let first_path = directory.path().join("opencode.db");
    let second_path = directory.path().join("opencode-next.db");
    let first = create_database(&first_path, false);
    insert_message(
        &first,
        "session-1",
        "message-shared",
        timestamp(),
        &exact_message("opencode-go", "priced-model", 1.0, 100, 0),
    );
    drop(first);

    let second = create_database(&second_path, false);
    insert_message(
        &second,
        "session-1",
        "message-shared",
        timestamp(),
        &exact_message("opencode-go", "priced-model", 2.0, 200, 0),
    );
    insert_message(
        &second,
        "session-2",
        "message-unique",
        timestamp() + 1_000,
        &exact_message("opencode", "priced-model", 3.0, 300, 0),
    );
    drop(second);

    let result = scan(vec![first_path, second_path]);
    let today = result.usage.today.unwrap();
    assert_eq!(today.tokens, 500);
    assert_eq!(today.estimated_cost_usd, Some(5.0));
    assert!(!today.cost_estimated);
}

#[test]
fn v2_only_projects_hosted_assistant_metering_and_skips_invalid_rows() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    let connection = Connection::open(&path).unwrap();
    create_v2_table(&connection);
    let provider = OpenCodeProvider::with_dependencies(
        OpenCodePaths::for_data_directory(directory.path().to_path_buf()),
        test_client("http://127.0.0.1:1"),
        usage_storage(directory.path()),
        pricing_store(directory.path()),
        now(),
    );
    let time = now().timestamp_millis();
    let hosted = r#"{"role":"assistant","model":{"providerID":"opencode"},"cost":9}"#;
    for (id, kind, data) in [
        ("broken", "assistant", "{"),
        ("user", "user", hosted),
        ("tool", "tool", hosted),
        ("  ", "assistant", hosted),
        (
            "local",
            "assistant",
            r#"{"providerID":"opencode","model":{"providerID":"other"},"cost":9}"#,
        ),
        (
            "alias",
            "assistant",
            r#"{"model":{"providerId":"opencode-go"},"cost":9}"#,
        ),
    ] {
        insert_v2_message(&connection, "session", id, kind, time, data);
    }
    insert_v2_message(&connection, "", "no-session", "assistant", time, hosted);
    assert!(!provider.has_local_credentials());
    assert!(scan(vec![path.clone()]).usage.daily.is_empty());

    // Non-metering subtrees are too deep for serde_json's default decoder.
    let mut opaque = serde_json::json!("not usage");
    for _ in 0..140 {
        opaque = serde_json::Value::Array(vec![opaque]);
    }
    let data = serde_json::json!({
        "providerID": "other", "modelID": "ignored", "body": opaque,
        "model": {"providerID":"opencode-go","id":"priced-model","options":opaque},
        "tokens": {"input":40,"output":10,"reasoning":5,"cache":{"read":35,"write":10},"other":opaque},
        "cost": 1.25
    });
    insert_v2_message(
        &connection,
        "session",
        "valid",
        "assistant",
        time,
        &data.to_string(),
    );
    insert_v2_message(&connection, "session", "expired", "assistant", 1, hosted);
    let super::database::DatabaseRead::Usable(database) =
        super::database::read_database(&path, time).unwrap()
    else {
        panic!("expected readable v2 database");
    };
    let [event] = database.events.as_slice() else {
        panic!("only the valid row at the cutoff should be retained");
    };
    assert_eq!(event.key(), ("session", "valid"));
    let record = event.clone().into_usage(&pricing());
    assert_eq!(record.model, "priced-model");
    assert_eq!(record.cache_usage, Some((35, 85)));

    assert!(provider.has_local_credentials());
    let today = provider.refresh().unwrap().usage.today.unwrap();
    assert_eq!(today.tokens, 100);
    assert_eq!(today.estimated_cost_usd, Some(1.25));
    assert!(!today.cost_estimated);
}

#[test]
fn v2_and_v1_remain_readable_when_the_other_schema_is_broken() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    let connection = create_database(&path, false);
    let time = now().timestamp_millis();
    insert_message(
        &connection,
        "s",
        "old",
        time,
        &exact_message("opencode", "priced-model", 0.5, 10, 0),
    );
    connection
        .execute_batch("CREATE TABLE session_message (id TEXT)")
        .unwrap();
    assert!(has_hosted_usage(&path).unwrap());
    assert_eq!(scan(vec![path.clone()]).usage.today.unwrap().tokens, 10);

    connection
        .execute_batch("DROP TABLE message; CREATE TABLE message (unexpected TEXT)")
        .unwrap();
    assert!(has_hosted_usage(&path).is_err());
    let scanner = OpenCodeUsageScanner::for_paths(vec![path.clone()]);
    assert_eq!(
        scanner.scan(now(), &pricing()).unwrap_err(),
        OpenCodeError::DatabaseUnreadable
    );

    connection
        .execute_batch("DROP TABLE session_message")
        .unwrap();
    create_v2_table(&connection);
    insert_v2_message(
        &connection,
        "s",
        "new",
        "assistant",
        time,
        r#"{"model":{"providerID":"opencode","id":"priced-model"},"tokens":{"input":20}}"#,
    );
    assert!(has_hosted_usage(&path).unwrap());
    assert_eq!(scan(vec![path]).usage.today.unwrap().tokens, 20);
}

#[test]
fn v2_migrated_messages_merge_evidence_but_distinct_sessions_count_separately() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    let connection = create_database(&path, true);
    create_v2_table(&connection);
    let time = now().timestamp_millis();
    for id in ["migrated", "distinct"] {
        insert_message(
            &connection,
            "s",
            id,
            time,
            &exact_message("opencode-go", "priced-model", 0.5, 10, 0),
        );
    }
    assert!(has_hosted_usage(&path).unwrap());
    insert_v2_message(
        &connection,
        "s",
        "migrated",
        "assistant",
        time,
        r#"{"model":{"providerID":"opencode-go","id":"priced-model"},"tokens":{"input":80,"output":20}}"#,
    );
    insert_v2_message(
        &connection,
        "other",
        "distinct",
        "assistant",
        time,
        r#"{"model":{"providerID":"opencode-go","id":"priced-model"},"tokens":{"input":20},"cost":0.25}"#,
    );
    let today = scan(vec![path]).usage.today.unwrap();
    assert_eq!(today.tokens, 130);
    assert_eq!(today.estimated_cost_usd, Some(1.25));
    assert!(!today.cost_estimated);
}

#[test]
fn v2_cross_database_zero_fee_applies_only_to_the_same_request() {
    let directory = tempdir().unwrap();
    let old = directory.path().join("opencode.db");
    let new = directory.path().join("opencode-next.db");
    let v1 = create_database(&old, false);
    let v2 = Connection::open(&new).unwrap();
    create_v2_table(&v2);
    let time = now().timestamp_millis();
    for (id, v2_time) in [("same", time), ("collision", time - 1000)] {
        insert_message(&v1, "s", id, time, &message_with_total(110).to_string());
        insert_v2_message(
            &v2,
            "s",
            id,
            "assistant",
            v2_time,
            r#"{"model":{"providerID":"opencode","id":"priced-model"},"tokens":{"input":5},"cost":0}"#,
        );
    }
    // The matching copy contributes its larger token count. The collision keeps
    // the charged request intact instead of applying its zero to unrelated tokens.
    let period = scan(vec![old, new]).usage.last_30_days.unwrap();
    assert_eq!(period.tokens, 115);
    assert_eq!(period.estimated_cost_usd, Some(0.0));
    assert!(!period.cost_estimated);
    assert!(period.estimate_complete);
}

#[test]
fn v2_migration_reuses_retained_v1_fee_and_reprices_missing_costs_after_removal() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    let connection = create_database(&path, false);
    let time = now().timestamp_millis();
    insert_message(
        &connection,
        "s",
        "migrated",
        time,
        &exact_message("opencode", "priced-model", 0.5, 10, 0),
    );
    let scanner = OpenCodeUsageScanner::for_paths(vec![path.clone()]);
    let original = scanner.scan(now(), &pricing()).unwrap().unwrap().usage;
    assert_eq!(original.today.unwrap().estimated_cost_usd, Some(0.5));
    connection.execute_batch("DROP TABLE message").unwrap();
    create_v2_table(&connection);
    insert_v2_message(
        &connection,
        "s",
        "migrated",
        "assistant",
        time,
        r#"{"model":{"providerID":"opencode","id":"priced-model"},"tokens":{"input":220}}"#,
    );
    insert_v2_message(
        &connection,
        "s",
        "estimated",
        "assistant",
        time,
        r#"{"model":{"providerID":"opencode","id":"priced-model"},"tokens":{"input":100,"output":10},"cost":null}"#,
    );
    let migrated = scanner
        .scan(now(), &pricing())
        .unwrap()
        .unwrap()
        .usage
        .today
        .unwrap();
    assert_eq!(migrated.tokens, 330);
    assert!((migrated.estimated_cost_usd.unwrap() - 0.50012).abs() < 1e-9);
    assert!(migrated.cost_estimated);
    drop(scanner);
    drop(connection);
    fs::remove_file(&path).unwrap();
    let reopened = OpenCodeUsageScanner::for_paths(vec![path]);
    assert!(reopened.has_hosted_usage());
    let retained = reopened
        .scan(now(), &pricing_with_rates(2.0, 4.0))
        .unwrap()
        .unwrap()
        .usage
        .today
        .unwrap();
    assert_eq!(retained.tokens, 330);
    assert!((retained.estimated_cost_usd.unwrap() - 0.50024).abs() < 1e-9);
    assert!(retained.cost_estimated);
}

#[test]
fn message_totals_win_over_step_parts_without_double_counting() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    let connection = create_database(&path, true);
    insert_message(
        &connection,
        "session-1",
        "message-1",
        timestamp(),
        &exact_message("opencode-go", "priced-model", 3.0, 100, 50),
    );
    connection
        .execute(
            "INSERT INTO part (id, message_id, session_id, time_created, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "part-1",
                "message-1",
                "session-1",
                timestamp(),
                serde_json::json!({
                    "type": "step-finish",
                    "cost": 3.0,
                    "tokens": {
                        "total": 150,
                        "input": 100,
                        "output": 50,
                        "reasoning": 0,
                        "cache": {"read": 0, "write": 0}
                    }
                })
                .to_string()
            ],
        )
        .unwrap();
    drop(connection);

    let today = scan(vec![path]).usage.today.unwrap();
    assert_eq!(today.tokens, 150);
    assert_eq!(today.estimated_cost_usd, Some(3.0));
}

#[test]
fn step_parts_fill_missing_message_totals_exactly() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    let connection = create_database(&path, true);
    insert_message(
        &connection,
        "session-1",
        "message-1",
        timestamp(),
        r#"{"role":"assistant","providerID":"opencode","modelID":"priced-model"}"#,
    );
    for (id, cost, input) in [("part-1", 1.25, 100_u64), ("part-2", 2.75, 200)] {
        connection
            .execute(
                "INSERT INTO part (id, message_id, session_id, time_created, data)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    id,
                    "message-1",
                    "session-1",
                    timestamp(),
                    serde_json::json!({
                        "type": "step-finish",
                        "cost": cost,
                        "tokens": {
                            "input": input,
                            "output": 0,
                            "reasoning": 0,
                            "cache": {"read": 0, "write": 0}
                        }
                    })
                    .to_string()
                ],
            )
            .unwrap();
    }
    drop(connection);

    let today = scan(vec![path]).usage.today.unwrap();
    assert_eq!(today.tokens, 300);
    assert_eq!(today.estimated_cost_usd, Some(4.0));
    assert!(!today.cost_estimated);
}

#[test]
fn epoch_second_rows_and_invalid_message_cost_fall_back_to_valid_parts() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    let connection = create_database(&path, true);
    let epoch_seconds = timestamp().div_euclid(1_000);
    insert_message(
        &connection,
        "session-1",
        "message-1",
        epoch_seconds,
        r#"{
            "role":"assistant",
            "providerID":"opencode-go",
            "modelID":"priced-model",
            "cost":null
        }"#,
    );
    connection
        .execute(
            "INSERT INTO part (id, message_id, session_id, time_created, data)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "part-1",
                "message-1",
                "session-1",
                epoch_seconds,
                serde_json::json!({
                    "type": "step-finish",
                    "cost": 1.5,
                    "tokens": {
                        "input": 100,
                        "output": 25,
                        "reasoning": 0,
                        "cache": {"read": 0, "write": 0}
                    }
                })
                .to_string()
            ],
        )
        .unwrap();
    drop(connection);

    assert!(has_hosted_usage(&path).unwrap());
    let result = scan(vec![path]);
    let today = result.usage.today.unwrap();
    assert_eq!(today.tokens, 125);
    assert_eq!(today.estimated_cost_usd, Some(1.5));
    assert!(!today.cost_estimated);
}

#[test]
fn missing_stored_cost_uses_pricing_and_marks_the_period_estimated() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    let connection = create_database(&path, false);
    insert_message(
        &connection,
        "session-1",
        "message-1",
        timestamp(),
        r#"{
            "role":"assistant",
            "providerID":"opencode",
            "modelID":"priced-model",
            "tokens":{
                "total":1000000,
                "input":1000000,
                "output":0,
                "reasoning":0,
                "cache":{"read":0,"write":0}
            }
        }"#,
    );
    drop(connection);

    let today = scan(vec![path]).usage.today.unwrap();
    assert_eq!(today.estimated_cost_usd, Some(1.0));
    assert!(today.cost_estimated);
}

#[test]
fn exact_zero_cost_is_usage_but_unknown_cost_stays_visible_as_incomplete() {
    let directory = tempdir().unwrap();
    let exact_path = directory.path().join("opencode.db");
    let exact = create_database(&exact_path, false);
    insert_message(
        &exact,
        "session-1",
        "message-zero",
        timestamp(),
        &exact_message("opencode", "priced-model", 0.0, 100, 0),
    );
    drop(exact);
    let exact_usage = scan(vec![exact_path]).usage;
    assert_eq!(
        exact_usage.today.as_ref().unwrap().estimated_cost_usd,
        Some(0.0)
    );
    assert!(!exact_usage.today.unwrap().cost_estimated);

    let unknown_path = directory.path().join("opencode-next.db");
    let unknown = create_database(&unknown_path, false);
    insert_message(
        &unknown,
        "session-2",
        "message-unknown",
        timestamp(),
        r#"{
            "role":"assistant",
            "providerID":"opencode",
            "modelID":"unknown-model",
            "tokens":{"input":50,"output":10,"cache":{"read":0,"write":0}}
        }"#,
    );
    drop(unknown);
    let unknown_usage = scan(vec![unknown_path]).usage;
    let unknown_today = unknown_usage.today.unwrap();
    assert_eq!(unknown_today.tokens, 60);
    assert_eq!(unknown_today.estimated_cost_usd, None);
    assert!(!unknown_today.estimate_complete);
    assert_eq!(unknown_usage.unknown_models, ["unknown-model"]);
}

#[test]
fn data_only_message_schema_is_supported_and_orphans_are_ignored_when_sessions_exist() {
    let directory = tempdir().unwrap();
    let variant_path = directory.path().join("opencode-variant.db");
    let variant = Connection::open(&variant_path).unwrap();
    variant
        .execute(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT)",
            [],
        )
        .unwrap();
    variant
        .execute(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "message-1",
                "session-1",
                serde_json::json!({
                    "role": "assistant",
                    "provider_id": "opencode",
                    "model_id": "priced-model",
                    "time_created": timestamp(),
                    "costUSD": 1.0,
                    "tokens": {"input": 10, "output": 5}
                })
                .to_string()
            ],
        )
        .unwrap();
    drop(variant);
    assert_eq!(scan(vec![variant_path]).usage.today.unwrap().tokens, 15);

    let orphan_path = directory.path().join("opencode-orphan.db");
    let orphan = create_database(&orphan_path, false);
    orphan
        .execute(
            "INSERT INTO message (id, session_id, time_created, data)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                "orphan",
                "missing-session",
                timestamp(),
                exact_message("opencode", "priced-model", 9.0, 900, 0)
            ],
        )
        .unwrap();
    drop(orphan);
    assert!(scan(vec![orphan_path]).usage.daily.is_empty());
}

#[test]
fn corrupt_missing_and_schema_drift_databases_do_not_blank_a_usable_source() {
    let directory = tempdir().unwrap();
    let good_path = directory.path().join("opencode.db");
    let good = create_database(&good_path, false);
    insert_message(
        &good,
        "session",
        "message",
        timestamp(),
        &exact_message("opencode", "priced-model", 1.0, 100, 0),
    );
    drop(good);

    let corrupt_path = directory.path().join("opencode-corrupt.db");
    fs::write(&corrupt_path, b"not a database").unwrap();
    let drift_path = directory.path().join("opencode-drift.db");
    let drift = Connection::open(&drift_path).unwrap();
    drift
        .execute("CREATE TABLE message (unexpected TEXT)", [])
        .unwrap();
    drop(drift);
    let missing_path = directory.path().join("opencode-missing.db");

    let result = scan(vec![corrupt_path, drift_path, missing_path, good_path]);
    assert_eq!(result.usage.today.unwrap().estimated_cost_usd, Some(1.0));
    assert_eq!(result.warnings.len(), 1);
    assert!(!result.warnings[0].contains(directory.path().to_string_lossy().as_ref()));
}

#[test]
fn all_present_unusable_databases_return_a_safe_typed_error() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("opencode.db");
    fs::write(&path, b"private-content-not-a-database").unwrap();
    let error = OpenCodeUsageScanner::for_paths(vec![path.clone()])
        .scan_paths(vec![path.clone()], now(), &pricing())
        .unwrap_err();
    assert_eq!(error, OpenCodeError::DatabaseUnreadable);
    assert!(!error.to_string().contains(path.to_string_lossy().as_ref()));
    assert!(!error.to_string().contains("private-content"));
}

#[test]
fn local_detection_requires_a_key_or_a_readable_hosted_usage_row() {
    let directory = tempdir().unwrap();
    let data_directory = directory.path();
    let paths = OpenCodePaths::for_data_directory(data_directory.to_path_buf());
    let provider = OpenCodeProvider::with_dependencies(
        paths.clone(),
        test_client("http://127.0.0.1:1"),
        usage_storage(data_directory),
        pricing_store(data_directory),
        now(),
    );
    assert!(!provider.has_local_credentials());

    let empty = create_database(&data_directory.join("opencode.db"), false);
    drop(empty);
    assert!(!provider.has_local_credentials());

    let connection = Connection::open(data_directory.join("opencode.db")).unwrap();
    insert_message(
        &connection,
        "session",
        "message-without-cost",
        timestamp(),
        r#"{
            "role":"assistant",
            "providerID":"opencode",
            "modelID":"priced-model",
            "tokens":{"total":100,"input":100,"output":0}
        }"#,
    );
    assert!(!provider.has_local_credentials());
    insert_message(
        &connection,
        "session",
        "message",
        timestamp(),
        &exact_message("opencode", "priced-model", 0.0, 0, 0),
    );
    drop(connection);
    assert!(provider.has_local_credentials());
}

#[test]
fn malformed_auth_does_not_blank_valid_database_usage() {
    let directory = tempdir().unwrap();
    fs::write(directory.path().join("auth.json"), "secret invalid json").unwrap();
    let connection = create_database(&directory.path().join("opencode.db"), false);
    insert_message(
        &connection,
        "session",
        "message",
        timestamp(),
        &exact_message("opencode", "priced-model", 1.0, 100, 0),
    );
    drop(connection);
    let provider = OpenCodeProvider::with_dependencies(
        OpenCodePaths::for_data_directory(directory.path().to_path_buf()),
        test_client("http://127.0.0.1:1"),
        usage_storage(directory.path()),
        pricing_store(directory.path()),
        now(),
    );
    let snapshot = provider.refresh().unwrap();
    assert_eq!(snapshot.usage.today.unwrap().estimated_cost_usd, Some(1.0));
    assert_eq!(snapshot.warnings.len(), 1);
    assert!(!snapshot.warnings[0].contains("secret"));
}

#[test]
fn absent_and_unreadable_sources_map_to_distinct_safe_categories() {
    let directory = tempdir().unwrap();
    let absent = OpenCodeProvider::with_dependencies(
        OpenCodePaths::for_data_directory(directory.path().to_path_buf()),
        test_client("http://127.0.0.1:1"),
        usage_storage(directory.path()),
        pricing_store(directory.path()),
        now(),
    )
    .refresh()
    .unwrap_err();
    assert_eq!(absent.kind(), ProviderErrorKind::Authentication);

    fs::write(directory.path().join("opencode.db"), b"corrupt").unwrap();
    let unreadable = OpenCodeProvider::with_dependencies(
        OpenCodePaths::for_data_directory(directory.path().to_path_buf()),
        test_client("http://127.0.0.1:1"),
        usage_storage(directory.path()),
        pricing_store(directory.path()),
        now(),
    )
    .refresh()
    .unwrap_err();
    assert_eq!(unreadable.kind(), ProviderErrorKind::LocalData);
    assert!(!unreadable
        .to_string()
        .contains(directory.path().to_string_lossy().as_ref()));
}

#[test]
fn account_usage_endpoint_populates_quotas_without_local_history() {
    let directory = tempdir().unwrap();
    fs::write(
        directory.path().join("auth.json"),
        r#"{"opencode-go":{"type":"api","key":"secret-key"}}"#,
    )
    .unwrap();
    let body = serde_json::json!({
        "usage": {
            "rolling": {"percent": 31, "resetsAt": "2026-08-12T12:00:00Z", "status": "ok"},
            "weekly": {"percent": 100, "resetsAt": "2026-08-17T00:00:00Z", "status": "rate-limited"},
            "monthly": {"percent": 72, "resetsAt": "2026-09-05T00:00:00Z", "status": "ok"}
        }
    })
    .to_string();
    let url = crate::providers::test_http::serve_once(200, &[], &body);
    let provider = OpenCodeProvider::with_dependencies(
        OpenCodePaths::for_data_directory(directory.path().to_path_buf()),
        test_client(&url),
        usage_storage(directory.path()),
        pricing_store(directory.path()),
        now(),
    );

    let snapshot = provider.refresh().unwrap();

    assert_eq!(snapshot.plan.as_deref(), Some("Go"));
    assert_eq!(snapshot.quotas[0].used_percent, 31.0);
    assert_eq!(snapshot.quotas[1].used_percent, 100.0);
    assert!(snapshot.usage.today.is_none());
}

#[test]
fn unavailable_account_quota_keeps_local_history_and_explains_the_error() {
    let directory = tempdir().unwrap();
    fs::write(
        directory.path().join("auth.json"),
        r#"{"opencode-go":{"type":"api","key":"secret-key"}}"#,
    )
    .unwrap();
    let connection = create_database(&directory.path().join("opencode.db"), false);
    insert_message(
        &connection,
        "session",
        "message",
        timestamp(),
        &exact_message("opencode", "priced-model", 1.0, 100, 0),
    );
    drop(connection);
    let url = crate::providers::test_http::serve_once(
        403,
        &[],
        r#"{"type":"error","error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}"#,
    );
    let provider = OpenCodeProvider::with_dependencies(
        OpenCodePaths::for_data_directory(directory.path().to_path_buf()),
        test_client(&url),
        usage_storage(directory.path()),
        pricing_store(directory.path()),
        now(),
    );

    let snapshot = provider.refresh().unwrap();

    assert!(snapshot.plan.is_none());
    assert!(snapshot.quotas.is_empty());
    assert!(snapshot.usage.today.is_some());
    assert!(snapshot
        .warnings
        .iter()
        .any(|warning| { warning.contains("OpenCode Go subscription required.") }));
}

#[test]
fn empty_readable_database_does_not_hide_missing_go_subscription() {
    let directory = tempdir().unwrap();
    fs::write(
        directory.path().join("auth.json"),
        r#"{"opencode-go":{"type":"api","key":"secret-key"}}"#,
    )
    .unwrap();
    let connection = create_database(&directory.path().join("opencode.db"), false);
    drop(connection);
    let url = crate::providers::test_http::serve_once(
        403,
        &[],
        r#"{"type":"error","error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}"#,
    );
    let provider = OpenCodeProvider::with_dependencies(
        OpenCodePaths::for_data_directory(directory.path().to_path_buf()),
        test_client(&url),
        usage_storage(directory.path()),
        pricing_store(directory.path()),
        now(),
    );

    let error = provider.refresh().unwrap_err();

    assert_eq!(error.kind(), ProviderErrorKind::Permission);
    assert_eq!(error.to_string(), "OpenCode Go subscription required.");
}

#[test]
fn transient_account_quota_failure_is_propagated_with_local_history() {
    let directory = tempdir().unwrap();
    fs::write(
        directory.path().join("auth.json"),
        r#"{"opencode-go":{"type":"api","key":"secret-key"}}"#,
    )
    .unwrap();
    let connection = create_database(&directory.path().join("opencode.db"), false);
    insert_message(
        &connection,
        "session",
        "message",
        timestamp(),
        &exact_message("opencode", "priced-model", 1.0, 100, 0),
    );
    drop(connection);
    let url = crate::providers::test_http::serve_once(429, &[], r#"{"type":"error"}"#);
    let provider = OpenCodeProvider::with_dependencies(
        OpenCodePaths::for_data_directory(directory.path().to_path_buf()),
        test_client(&url),
        usage_storage(directory.path()),
        pricing_store(directory.path()),
        now(),
    );

    let error = provider.refresh().unwrap_err();

    assert_eq!(error.kind(), ProviderErrorKind::RateLimited);
}
