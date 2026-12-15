use std::{env, fs, path::Path, sync::Arc};

use chrono::DateTime;
use reqwest::StatusCode;
use rusqlite::Connection;
use serde_json::{json, Value};

use super::{
    account_identity_key,
    client::test_support::{header, TestServer},
    CodexError, CodexProvider, PricingStore, ProviderSnapshot, Storage,
};

const START: i64 = 1_800_000_000;
const ACCOUNT: &str = "fixture-a";
const OTHER: &str = "fixture-b";

fn login(path: &Path, account: Option<&str>, token: &str) {
    let mut document = json!({"tokens": {
        "account_id": account, "access_token": token, "refresh_token": token
    }});
    if token == "expired" {
        document["last_refresh"] = json!("2020-01-01T00:00:00Z");
    }
    fs::write(path, document.to_string()).unwrap();
}

fn poll(provider: &CodexProvider, seconds: i64) -> Result<ProviderSnapshot, CodexError> {
    provider
        .refresh_with_identity(|| DateTime::from_timestamp(START + seconds, 0).unwrap())
        .map(|(snapshot, _)| snapshot)
}

fn coverage(db: &Connection, through: i64, checked: i64) {
    account_coverage(db, ACCOUNT, through, checked);
}

fn account_coverage(db: &Connection, account: &str, through: i64, checked: i64) {
    let state = db.query_row(
        "SELECT through_ms,checked_ms,complete FROM quota_coverage WHERE source='wham' AND identity_key=?1",
        [account_identity_key(account)],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?)),
    ).unwrap();
    assert_eq!(
        state,
        (
            (START + through) * 1000,
            (START + checked) * 1000,
            through == checked
        )
    );
}

#[test]
fn failed_polls_survive_reopen_without_splicing_receipts_or_crossing_accounts() {
    // Exercise real candidate discovery, reload and local scanning without ever
    // changing the home directories of tests running in parallel.
    const CHILD: &str = "TOKENLEDGER_TEST_CODEX_RECEIPTS";
    let Some(home) = env::var_os(CHILD) else {
        let root = tempfile::tempdir().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let name = format!(
            "{module}::failed_polls_survive_reopen_without_splicing_receipts_or_crossing_accounts"
        );
        let output = crate::child_process::background_command(
            &env::current_exe().unwrap().to_string_lossy(),
        )
        .args(["--exact", &name, "--nocapture"])
        .env(CHILD, root.path())
        .env("HOME", root.path())
        .env("USERPROFILE", root.path())
        .env("LOCALAPPDATA", root.path())
        .env_remove("CODEX_HOME")
        .env_remove("OMP_HOME")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CODING_AGENT_SESSION_DIR")
        .output()
        .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("running 1 test"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    assert_eq!(env::var_os("HOME").as_ref(), Some(&home));
    let root = Path::new(&home);
    let auth = root.join(".config/codex/auth.json");
    let fallback = root.join(".codex/auth.json");
    fs::create_dir_all(root.join(".config/codex")).unwrap();
    fs::create_dir_all(root.join(".codex/sessions")).unwrap();
    assert_eq!(super::auth::auth_paths(), [auth.clone(), fallback.clone()]);
    let switched = auth.clone();
    let secondary = fallback.clone();
    let server = TestServer::start(move |request| {
        if request.starts_with("GET /reset-credits ") {
            // The optional credits endpoint is not a weekly receipt.
            return (StatusCode::SERVICE_UNAVAILABLE, json!({}));
        }
        if request.starts_with("POST /token ") {
            if request.contains("refresh_token=cas-") {
                let id = if request.contains("refresh_token=cas-peer") {
                    OTHER
                } else {
                    ACCOUNT
                };
                login(&switched, Some(id), "ok");
                return (StatusCode::OK, json!({"access_token":"must-not-overwrite"}));
            }
            if request.contains("refresh_token=displaced") {
                login(&switched, Some(ACCOUNT), "ok");
            }
            return if request.contains("refresh_token=rotate") {
                (StatusCode::OK, json!({"access_token":"ok"}))
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    json!({"error":"refresh_token_expired"}),
                )
            };
        }
        let authorization = header(request, "Authorization");
        if authorization == Some("Bearer restore") {
            login(&switched, Some(OTHER), "displaced");
        }
        match authorization {
            Some("Bearer ok" | "Bearer restore") => (
                StatusCode::OK,
                json!({
                    "account_id": header(request, "ChatGPT-Account-Id"), "rate_limit": {"primary_window": {
                        "limit_window_seconds": 604800, "used_percent": 0, "reset_at": START + 604800
                    }}
                }),
            ),
            Some("Bearer malformed") => (StatusCode::OK, Value::Null),
            Some("Bearer no-week") => (StatusCode::OK, json!({"plan_type":"plus"})),
            Some("Bearer fallback-switch" | "Bearer fallback-unknown") => {
                let next = (authorization == Some("Bearer fallback-switch")).then_some(ACCOUNT);
                login(&secondary, next, "ok");
                (StatusCode::TOO_MANY_REQUESTS, json!({}))
            }
            Some(
                "Bearer rotate" | "Bearer cas-peer" | "Bearer cas-switch" | "Bearer displaced",
            ) => (StatusCode::UNAUTHORIZED, json!({})),
            Some("Bearer timestamp") => {
                let mut document: Value =
                    serde_json::from_slice(&fs::read(&switched).unwrap()).unwrap();
                document["last_refresh"] = json!("2027-01-15T08:00:00Z");
                fs::write(&switched, document.to_string()).unwrap();
                (StatusCode::TOO_MANY_REQUESTS, json!({}))
            }
            Some("Bearer peer" | "Bearer switch") => {
                login(&switched, Some(OTHER), "ok");
                (StatusCode::TOO_MANY_REQUESTS, json!({}))
            }
            Some("Bearer unidentified") => {
                login(&switched, None, "ok");
                (StatusCode::TOO_MANY_REQUESTS, json!({}))
            }
            _ => (StatusCode::TOO_MANY_REQUESTS, json!({})),
        }
    });
    let path = root.join("usage.db");
    let pricing =
        Arc::new(PricingStore::new_without_refresh_for_test(root.join("pricing")).unwrap());
    let open = || CodexProvider {
        account_identity: Some(account_identity_key(ACCOUNT)),
        storage: Arc::new(Storage::open(&path).unwrap()),
        pricing: pricing.clone(),
        client: server.client(),
    };
    let provider = open();
    login(&auth, Some(ACCOUNT), "ok");
    let mut cached = poll(&provider, 0).unwrap();
    cached.usage.unknown_models.push("cached-model".into());
    provider
        .storage
        .save_snapshot_for_identity(&cached, provider.account_identity.as_deref())
        .unwrap();
    login(&auth, Some(ACCOUNT), "malformed");
    assert!(matches!(
        poll(&provider, 15),
        Err(CodexError::InvalidResponse)
    ));
    drop(provider);

    let provider = open();
    let db = Connection::open(&path).unwrap();
    coverage(&db, 0, 15);
    login(&auth, Some(ACCOUNT), "rotate");
    poll(&provider, 30).unwrap();
    coverage(&db, 30, 30);
    login(&auth, Some(ACCOUNT), "throttled");
    assert!(matches!(
        poll(&provider, 45),
        Err(CodexError::RequestFailed(429))
    ));
    coverage(&db, 30, 45);
    login(&auth, Some(ACCOUNT), "ok");
    poll(&provider, 60).unwrap();
    login(&auth, Some(ACCOUNT), "expired");
    assert!(matches!(
        poll(&provider, 75),
        Err(CodexError::SessionExpired)
    ));
    coverage(&db, 60, 75);
    login(&auth, Some(ACCOUNT), "ok");
    poll(&provider, 90).unwrap();

    // Fail after coverage has been touched in the real local scan. Its rollback
    // must not roll back the loss, or replace the live quota with cached data.
    db.execute_batch(
        "CREATE TRIGGER reject_scan BEFORE INSERT ON quota_observations
        WHEN NEW.source='wham' BEGIN SELECT RAISE(ABORT,'scan failure'); END;",
    )
    .unwrap();
    let partial = poll(&provider, 105).unwrap();
    assert!(!partial.warnings.is_empty());
    assert_eq!(partial.usage.unknown_models, ["cached-model"]);
    assert_eq!(partial.quotas[0].id, "weekly");
    coverage(&db, 90, 105);
    db.execute_batch("DROP TRIGGER reject_scan").unwrap();
    poll(&provider, 120).unwrap();

    // An expired first candidate followed by a successful second one is not loss.
    login(&auth, Some(ACCOUNT), "expired");
    login(&fallback, Some(ACCOUNT), "ok");
    poll(&provider, 135).unwrap();
    fs::remove_file(&fallback).unwrap();
    coverage(&db, 135, 135);
    let plateaus: (i64, i64) = db
        .query_row(
            "SELECT count(*),max(sample_count) FROM quota_plateaus WHERE source='wham'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(plateaus, (5, 2));

    for (account, token) in [
        (Some(OTHER), "wrong"),
        (None, "unknown"),
        (Some(ACCOUNT), "switch"),
    ] {
        login(&auth, account, token);
        assert!(matches!(
            provider.refresh(),
            Err(CodexError::RequestFailed(429))
        ));
    }
    coverage(&db, 135, 135);
    let gaps = db
        .prepare("SELECT first_ms,last_ms FROM quota_gaps WHERE source='wham' ORDER BY first_ms")
        .unwrap()
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        gaps,
        [0, 30, 60, 90].map(|s| ((START + s) * 1000 + 1, (START + s + 30) * 1000 - 1))
    );

    // A failed journal write rolls back the gap, not the original HTTP error.
    login(&auth, Some(ACCOUNT), "throttled");
    db.execute_batch(
        "CREATE TRIGGER reject_loss BEFORE INSERT ON quota_coverage
        WHEN NEW.source='wham' AND NEW.complete=0 BEGIN SELECT RAISE(ABORT,'loss failure'); END;",
    )
    .unwrap();
    assert!(matches!(
        poll(&provider, 150),
        Err(CodexError::RequestFailed(429))
    ));
    coverage(&db, 135, 135);
    let open_losses: i64 = db
        .query_row(
            "SELECT count(*) FROM quota_gaps WHERE source='wham' AND last_ms IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(open_losses, 0);

    for launch in [Some(ACCOUNT), None] {
        if let Some(account) = launch {
            login(&auth, Some(account), "ok");
        } else {
            fs::remove_file(&auth).unwrap();
        }
        let path = root.join(if launch.is_some() {
            "switched.db"
        } else {
            "signed-in.db"
        });
        let open = || {
            let mut provider =
                CodexProvider::new(Arc::new(Storage::open(&path).unwrap()), pricing.clone())
                    .unwrap();
            provider.client = server.client();
            provider
        };
        let runtime = open();
        assert_eq!(runtime.account_identity, launch.map(account_identity_key));
        if launch.is_some() {
            poll(&runtime, 0).unwrap();
        }
        // Keep the same provider across sign-in, loss and recovery.
        login(&auth, Some(OTHER), "ok");
        poll(&runtime, 0).unwrap();
        // The source is edited by the peer while the request is in flight.
        let rotation = if launch.is_some() {
            "peer"
        } else {
            "timestamp"
        };
        login(&auth, Some(OTHER), rotation);
        assert!(matches!(
            poll(&runtime, 15),
            Err(CodexError::RequestFailed(429))
        ));
        let journal = Connection::open(&path).unwrap();
        account_coverage(&journal, OTHER, 0, 15);
        if launch.is_some() {
            coverage(&journal, 0, 0);
        }
        if rotation == "timestamp" {
            login(&auth, Some(OTHER), "ok");
        }
        poll(&runtime, 30).unwrap();
        drop(journal);
        drop(runtime);

        let runtime = open();
        let journal = Connection::open(&path).unwrap();
        account_coverage(&journal, OTHER, 30, 30);
        let (first, last, segments): (i64, i64, i64) = journal
            .query_row(
                "SELECT first_ms,last_ms,(SELECT count(*) FROM quota_plateaus
                WHERE source='wham' AND identity_key=?1)
             FROM quota_gaps WHERE source='wham' AND identity_key=?1",
                [account_identity_key(OTHER)],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (first, last, segments),
            (START * 1000 + 1, (START + 30) * 1000 - 1, 2)
        );

        // A missing account or a real switch observed during the guarded
        // token write cannot be used to record a loss for either account.
        login(&auth, Some(OTHER), "unidentified");
        assert!(matches!(
            poll(&runtime, 33),
            Err(CodexError::RequestFailed(429))
        ));
        login(&auth, Some(OTHER), "cas-switch");
        assert!(matches!(
            poll(&runtime, 36),
            Err(CodexError::AccountChanged)
        ));
        account_coverage(&journal, OTHER, 30, 30);
        if launch.is_some() {
            coverage(&journal, 0, 0);
        }

        // B -> A at the failed token exchange, then A -> B while the
        // fallback succeeds. Rechecking B only at the end would be unsafe.
        login(&auth, Some(OTHER), "displaced");
        login(&fallback, Some(ACCOUNT), "restore");
        poll(&runtime, 40).unwrap();
        account_coverage(&journal, OTHER, 30, 30);
        coverage(&journal, 40, 40);

        // A fallback for another account neither fills B's missed poll nor
        // redirects the failure into A, even if it also fails.
        login(&auth, Some(OTHER), "expired");
        login(&fallback, Some(ACCOUNT), "ok");
        poll(&runtime, 45).unwrap();
        account_coverage(&journal, OTHER, 30, 45);
        coverage(&journal, 45, 45);
        login(&auth, Some(OTHER), "ok");
        poll(&runtime, 60).unwrap();
        login(&auth, Some(OTHER), "expired");
        login(&fallback, Some(ACCOUNT), "throttled");
        assert!(matches!(
            poll(&runtime, 75),
            Err(CodexError::RequestFailed(429))
        ));
        account_coverage(&journal, OTHER, 60, 75);
        coverage(&journal, 45, 75);
        fs::remove_file(&fallback).unwrap();

        // A concurrent same-account refresh still rejects our stale write.
        // Its missed receipt survives restart, and the peer's token works.
        login(&auth, Some(OTHER), "ok");
        poll(&runtime, 90).unwrap();
        login(&auth, Some(OTHER), "cas-peer");
        assert!(matches!(
            poll(&runtime, 105),
            Err(CodexError::AccountChanged)
        ));
        drop(journal);
        drop(runtime);
        let runtime = open();
        let journal = Connection::open(&path).unwrap();
        account_coverage(&journal, OTHER, 90, 105);
        poll(&runtime, 120).unwrap();
        account_coverage(&journal, OTHER, 120, 120);
    }
    retried_pool_coverage(root, &server, &pricing);
    server.finish();
}

fn retried_pool_coverage(root: &Path, server: &TestServer, pricing: &Arc<PricingStore>) {
    let path = root.join("retries.db");
    let auth = root.join(".config/codex/auth.json");
    let fallback = root.join(".codex/auth.json");
    let open = || CodexProvider {
        account_identity: Some(account_identity_key(ACCOUNT)),
        storage: Arc::new(Storage::open(&path).unwrap()),
        pricing: pricing.clone(),
        client: server.client(),
    };
    let provider = open();
    let db = Connection::open(&path).unwrap();
    for id in [ACCOUNT, OTHER] {
        login(&auth, Some(id), "ok");
        poll(&provider, 0).unwrap();
    }

    // Both candidates initially select B. The first failure is proven, but
    // the second request switches to A or loses its identity before its 429.
    for (at, token) in [(15, "fallback-switch"), (45, "fallback-unknown")] {
        login(&auth, Some(OTHER), "expired");
        login(&fallback, Some(OTHER), token);
        assert!(matches!(
            poll(&provider, at),
            Err(CodexError::RequestFailed(429))
        ));
        account_coverage(&db, OTHER, at - 15, at);
        coverage(&db, 0, 0);
        login(&auth, Some(OTHER), "ok");
        poll(&provider, at + 15).unwrap();
    }

    // A displayable response without a weekly receipt independently records
    // a gap. A genuine receipt from the same pool, in contrast, fills the poll.
    login(&auth, Some(OTHER), "expired");
    login(&fallback, Some(OTHER), "no-week");
    poll(&provider, 75).unwrap();
    account_coverage(&db, OTHER, 60, 75);
    login(&fallback, Some(OTHER), "ok");
    poll(&provider, 90).unwrap();
    poll(&provider, 105).unwrap();
    account_coverage(&db, OTHER, 105, 105);
    login(&fallback, Some(OTHER), "throttled");
    assert!(matches!(
        poll(&provider, 120),
        Err(CodexError::RequestFailed(429))
    ));
    account_coverage(&db, OTHER, 105, 120);
    login(&fallback, Some(OTHER), "ok");
    poll(&provider, 135).unwrap();
    login(&fallback, Some(ACCOUNT), "ok");
    poll(&provider, 150).unwrap();
    account_coverage(&db, OTHER, 135, 150);
    coverage(&db, 150, 150);
    drop(db);
    drop(provider);

    let provider = open();
    login(&auth, Some(OTHER), "ok");
    poll(&provider, 165).unwrap();
    let db = Connection::open(&path).unwrap();
    account_coverage(&db, OTHER, 165, 165);
    let gaps = db
        .prepare("SELECT first_ms,last_ms FROM quota_gaps WHERE source='wham' ORDER BY first_ms")
        .unwrap()
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        gaps,
        [0, 30, 60, 105, 135].map(|s| ((START + s) * 1000 + 1, (START + s + 30) * 1000 - 1))
    );
    let segments: (i64, i64) = db.query_row(
        "SELECT count(*),max(sample_count) FROM quota_plateaus WHERE source='wham' AND identity_key=?1",
        [account_identity_key(OTHER)], |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!(segments, (6, 2));
}
