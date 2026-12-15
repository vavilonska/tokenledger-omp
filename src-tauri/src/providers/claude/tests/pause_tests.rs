use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
};

use chrono::{Duration, Utc};
use rusqlite::Connection;
use tempfile::tempdir;

use super::{
    accounts, credential_json, definition_for, ClaudeClient, ClaudeCredentialScope,
    ClaudeOAuthConfig, ClaudeProvider, ClaudeRuntimeConfig,
};
use crate::{
    models::{ProviderDefinition, ProviderSnapshot, ProviderViewState, SnapshotSource},
    pricing::PricingStore,
    providers::{
        claude::{
            auth::{load_candidates, ClaudeCredentialGeneration},
            pause::next_rate_limit,
            update_cached_view,
        },
        test_http, CacheIdentity, ProviderError, ProviderRefresh, ProviderRegistry, UsageProvider,
    },
    service::ProviderService,
    storage::Storage,
};

// Only the endpoint is supplied by the test. Use the normal credential, ledger, HTTP,
// service and persistence paths, without changing the process environment.
struct AtEndpoint {
    runtime: ClaudeProvider,
    base: Mutex<String>,
}

impl AtEndpoint {
    fn new(storage: &Arc<Storage>, root: &Path, id: &str) -> Arc<Self> {
        let scope = ClaudeCredentialScope::ConfigDir {
            path: root.into(),
            keychain_literal: root.to_string_lossy().into_owned(),
        };
        let runtime = ClaudeProvider::new_scoped(
            ClaudeRuntimeConfig {
                definition: definition_for(id, "Claude", id == "claude"),
                account_identity: accounts::identity_for_scope(&scope),
                credential_scope: scope,
                log_roots: vec![root.into()],
                include_standard_logs: false,
                include_pi: false,
            },
            storage.clone(),
            Arc::new(PricingStore::new_without_refresh_for_test(root.join("pricing")).unwrap()),
            ClaudeClient::new().unwrap(),
        );
        Arc::new(Self {
            runtime,
            base: Mutex::new("http://127.0.0.1:0".into()),
        })
    }

    fn respond(&self, status: u16, headers: &[(&str, &str)], body: &str) {
        *self.base.lock().unwrap() = test_http::serve_once(status, headers, body);
    }

    fn read(&self, force: bool) -> Result<ProviderRefresh, ProviderError> {
        let base = self.base.lock().unwrap();
        let config = ClaudeOAuthConfig {
            usage_url: format!("{base}/usage"),
            refresh_url: format!("{base}/token"),
            client_id: "fixture".into(),
        };
        self.runtime
            .refresh_inner_with_config(&config, force)
            .map_err(|error| self.runtime.provider_error(error))
    }

    fn key(&self) -> String {
        let candidates = load_candidates(&self.runtime.credential_scope);
        ClaudeCredentialGeneration::from_candidates(&candidates).cache_key(
            &candidates[0],
            self.runtime.provider_id(),
            self.runtime.account_identity.as_deref().unwrap(),
        )
    }
}

impl UsageProvider for AtEndpoint {
    fn definition(&self) -> ProviderDefinition {
        self.runtime.definition()
    }
    fn has_local_credentials(&self) -> bool {
        self.runtime.has_local_credentials()
    }
    fn uses_snapshot_cache(&self) -> bool {
        self.runtime.uses_snapshot_cache()
    }
    fn cache_identity(&self) -> CacheIdentity<'_> {
        self.runtime.cache_identity()
    }
    fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
        self.read(true).map(|refresh| refresh.snapshot)
    }
    fn refresh_for_service(&self) -> Result<ProviderRefresh, ProviderError> {
        self.read(true)
    }
    fn refresh_when_due(&self) -> Result<ProviderRefresh, ProviderError> {
        self.read(false)
    }
    fn can_reuse_paused_view(&self) -> bool {
        self.runtime.can_reuse_paused_view()
    }
    fn accept_refresh(&self, refresh: &ProviderRefresh) {
        self.runtime.accept_refresh(refresh);
    }
}

fn service(storage: &Arc<Storage>, providers: Vec<Arc<dyn UsageProvider>>) -> Arc<ProviderService> {
    Arc::new(ProviderService::new(
        Arc::new(ProviderRegistry::new(providers).unwrap()),
        storage.clone(),
    ))
}

fn refresh(service: &Arc<ProviderService>, id: &str, force: bool) -> ProviderViewState {
    tauri::async_runtime::block_on(service.refresh(id, force))
}

fn login(root: &Path, org: &str, access: &str) {
    fs::create_dir_all(root.join("projects")).unwrap();
    fs::write(
        root.join(".claude.json"),
        format!(r#"{{"oauthAccount":{{"accountUuid":"account-a","organizationUuid":"{org}"}}}}"#),
    )
    .unwrap();
    fs::write(
        root.join(".credentials.json"),
        credential_json(access, "refresh-a", "max"),
    )
    .unwrap();
}

fn log_event(root: &Path, id: &str, tokens: u64) {
    let event = serde_json::json!({
        "timestamp": (Utc::now() - Duration::seconds(10)).to_rfc3339(),
        "requestId": id,
        "message": {"id":id, "model":"claude-sonnet-4-6", "usage":{"input_tokens":tokens,"output_tokens":0}}
    });
    fs::write(
        root.join("projects").join(format!("{id}.jsonl")),
        event.to_string(),
    )
    .unwrap();
}

const SUCCESS: &str = r#"{"five_hour":{"utilization":35,"resets_at":"2001-01-01T00:00:00Z"},"seven_day":{"utilization":25,"resets_at":"2099-01-01T00:00:00Z"}}"#;

#[test]
fn pause_keeps_verified_limits_and_new_ledger_without_replacing_saved_success() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    login(root, "one", "access-a");
    log_event(root, "first", 15);
    let database = root.join("usage.db");
    let storage = Arc::new(Storage::open(&database).unwrap());
    let provider = AtEndpoint::new(&storage, root, "claude");
    let key = provider.key();
    provider.respond(200, &[], SUCCESS);
    let good = refresh(&service(&storage, vec![provider]), "claude", true)
        .snapshot
        .unwrap();
    let connection = Connection::open(&database).unwrap();
    let persisted = || {
        connection
            .query_row(
                "SELECT payload FROM provider_snapshots WHERE provider_id='claude'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    let saved = persisted();
    assert_eq!(good.usage.last_30_days.as_ref().unwrap().tokens, 15);
    fs::remove_file(root.join("projects/first.jsonl")).unwrap();
    log_event(root, "second", 9);
    let provider = AtEndpoint::new(&storage, root, "claude");
    let app = service(&storage, vec![provider.clone()]);
    provider.respond(429, &[("Retry-After", "2820")], "Too Many Requests");
    let state = refresh(&app, "claude", true);
    assert!(state.error.is_none());
    assert_eq!(state.source, SnapshotSource::Cache);
    assert!(state.stale && app.state().providers["claude"].stale);
    let deadline = state.paused_until.unwrap();
    let mut paused = state.snapshot.unwrap();
    assert_eq!(paused.quotas, good.quotas[1..]);
    assert_eq!(paused.refreshed_at, good.refreshed_at);
    assert_eq!(paused.usage.last_30_days.as_ref().unwrap().tokens, 24);
    assert!(paused.notices[0].message.contains("47 minutes"));
    assert_eq!(app.state().next_refresh_at, Some(deadline));
    assert!(update_cached_view(&mut paused, deadline, deadline));
    let reset = paused.quotas[0].resets_at.unwrap();
    assert_eq!(
        app.quota_expiry_schedule(&["claude".into()], deadline, reset)
            .0,
        ["claude"]
    );
    assert!(!update_cached_view(&mut paused, deadline, reset));
    assert!(paused.quotas.is_empty());
    assert!(!paused.notices[0].message.contains("last successful"));
    assert_eq!(persisted(), saved);
    let count = |sql| {
        connection
            .query_row(sql, [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    assert_eq!(
        count("SELECT sum(tokens) FROM daily_usage WHERE provider_id='claude'"),
        15
    );
    assert_eq!(
        count("SELECT count(*) FROM local_usage_events WHERE provider_id='claude'"),
        2
    );
    let limit = storage.load_claude_rate_limit(&key).unwrap().unwrap();
    assert_eq!(limit.consecutive_limits, 1);
    drop(app);
    drop(provider);
    drop(storage);

    let storage = Arc::new(Storage::open(&database).unwrap());
    let restarted = service(&storage, vec![AtEndpoint::new(&storage, root, "claude")]);
    for force in [false, true] {
        let state = refresh(&restarted, "claude", force);
        assert!(state.error.is_none() && state.stale);
        assert_eq!(state.paused_until, Some(limit.retry_at));
        assert_eq!(state.snapshot.unwrap().refreshed_at, good.refreshed_at);
    }
    assert_eq!(storage.load_claude_rate_limit(&key).unwrap(), Some(limit));
    let expire = || {
        assert_eq!(
            connection
                .execute(
                    "UPDATE claude_rate_limits SET retry_at_ms=0 WHERE identity_key=?1",
                    [&key]
                )
                .unwrap(),
            1
        );
    };
    expire();
    let provider = AtEndpoint::new(&storage, root, "claude");
    provider.respond(429, &[], "");
    let retry = refresh(&service(&storage, vec![provider]), "claude", false);
    assert!(retry.stale);
    assert!(retry.snapshot.unwrap().notices[0]
        .message
        .contains("10 minutes"));
    assert_eq!(
        storage
            .load_claude_rate_limit(&key)
            .unwrap()
            .unwrap()
            .consecutive_limits,
        2
    );
    expire();
    let provider = AtEndpoint::new(&storage, root, "claude");
    provider.respond(
        200,
        &[],
        r#"{"seven_day":{"utilization":42,"resets_at":"2099-01-01T00:00:00Z"}}"#,
    );
    let recovered = refresh(&service(&storage, vec![provider]), "claude", false);
    assert_eq!(recovered.source, SnapshotSource::Live);
    assert!(!recovered.stale && recovered.paused_until.is_none());
    let snapshot = recovered.snapshot.unwrap();
    assert_eq!(snapshot.quotas[0].used_percent, 42.0);
    assert!(snapshot.notices.is_empty());
    assert!(storage.load_claude_rate_limit(&key).unwrap().is_none());
    let recent = refresh(
        &service(&storage, vec![AtEndpoint::new(&storage, root, "claude")]),
        "claude",
        false,
    );
    assert!(recent.error.is_none() && !recent.stale);
    assert_eq!(recent.source, SnapshotSource::Cache);
    let recent = recent.snapshot.unwrap();
    assert_eq!(recent.refreshed_at, snapshot.refreshed_at);
    assert_eq!(recent.quotas, snapshot.quotas);
}

#[test]
fn initial_limit_schedules_one_wait_without_faking_limits_or_rescanning() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    login(root, "one", "access-a");
    let storage = Arc::new(Storage::open(&root.join("usage.db")).unwrap());
    let provider = AtEndpoint::new(&storage, root, "claude");
    provider.respond(429, &[("Retry-After", "1")], "");
    let app = service(&storage, vec![provider]);
    let state = refresh(&app, "claude", false);
    assert_eq!(state.source, SnapshotSource::Cache);
    assert!(!state.stale && state.error.is_none());
    let snapshot = state.snapshot.unwrap();
    assert!(snapshot.quotas.is_empty() && snapshot.value_metrics.is_empty());
    assert_eq!(snapshot.notices[0].message, "Retrying in about 5 minutes");
    assert!(
        app.next_refresh_delay(&["claude".into()]).unwrap() > std::time::Duration::from_secs(290)
    );
    log_event(root, "late", 28);
    let skipped = refresh(&app, "claude", false);
    assert_eq!(skipped.snapshot.unwrap(), snapshot);
    let local = refresh(&app, "claude", true);
    assert!(!local.stale && local.error.is_none());
    assert_eq!(local.paused_until, state.paused_until);
    assert_eq!(
        local.snapshot.unwrap().usage.last_30_days.unwrap().tokens,
        28
    );
}

#[test]
fn expired_pause_retries_once_then_honors_failure_backoff_only_for_the_verified_login() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    login(root, "one", "access-a");
    let storage = Arc::new(Storage::open(&root.join("usage.db")).unwrap());
    let provider = AtEndpoint::new(&storage, root, "claude");
    let app = service(&storage, vec![provider.clone()]);
    provider.respond(200, &[], SUCCESS);
    let good = refresh(&app, "claude", true).snapshot.unwrap();
    provider.respond(429, &[], "");
    let paused = refresh(&app, "claude", true);
    assert!(paused.stale && paused.paused_until.is_some());

    // Move the two in-process clocks past the wait without sleeping for five minutes.
    let expired = Utc::now() - Duration::seconds(1);
    provider
        .runtime
        .live_usage
        .lock()
        .unwrap()
        .expire_limit_for_test(expired);
    app.expire_pause_for_test("claude", expired);
    provider.respond(500, &[], "{}");
    let failed = refresh(&app, "claude", false);
    assert_eq!(
        failed.error_kind,
        Some(crate::models::ProviderErrorKind::Network)
    );
    assert_eq!(failed.paused_until, Some(expired));
    assert!(failed.stale);
    assert_eq!(failed.snapshot.as_ref().unwrap().quotas, good.quotas[1..]);

    // This one-shot response must remain unconsumed by another provider's quick batch.
    provider.respond(
        200,
        &[],
        r#"{"seven_day":{"utilization":73,"resets_at":"2099-01-01T00:00:00Z"}}"#,
    );
    let skipped = refresh(&app, "claude", false);
    assert_eq!(skipped.error, failed.error);
    assert_eq!(skipped.last_attempt_at, failed.last_attempt_at);
    assert_eq!(skipped.snapshot, failed.snapshot);

    login(root, "one", "access-b");
    let changed = refresh(&app, "claude", false);
    assert!(changed.error.is_none() && !changed.stale && changed.paused_until.is_none());
    assert_eq!(changed.source, SnapshotSource::Live);
    assert_eq!(changed.snapshot.unwrap().quotas[0].used_percent, 73.0);
}

#[test]
fn changed_generation_org_card_and_unresolved_login_cannot_reuse_limits() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    login(root, "one", "access-a");
    let storage = Arc::new(Storage::open(&root.join("usage.db")).unwrap());
    let a = AtEndpoint::new(&storage, root, "claude");
    let b = AtEndpoint::new(&storage, root, "claude@1234abcd");
    let app = service(&storage, vec![a.clone(), b.clone()]);
    a.respond(200, &[], SUCCESS);
    assert_eq!(refresh(&app, "claude", true).source, SnapshotSource::Live);
    a.respond(429, &[], "rate limited");
    assert!(refresh(&app, "claude", true).stale);
    let original = a.key();
    let assert_empty = |state: ProviderViewState| {
        assert!(!state.stale && state.error.is_none());
        assert_eq!(state.source, SnapshotSource::Cache);
        let snapshot = state.snapshot.unwrap();
        assert!(snapshot.quotas.is_empty() && snapshot.value_metrics.is_empty());
        assert!(!snapshot.notices[0].message.contains("last successful"));
    };
    b.respond(429, &[], "");
    assert_empty(refresh(&app, "claude@1234abcd", true));
    assert_ne!(original, b.key());
    login(root, "one", "replacement");
    a.respond(429, &[], "");
    assert_empty(refresh(&app, "claude", false));
    assert_ne!(original, a.key());
    assert_eq!(
        storage
            .load_claude_rate_limit(&a.key())
            .unwrap()
            .unwrap()
            .consecutive_limits,
        1
    );
    login(root, "one", "forced-replacement");
    a.respond(429, &[], "");
    assert_empty(refresh(&app, "claude", true));
    assert_eq!(
        storage
            .load_claude_rate_limit(&a.key())
            .unwrap()
            .unwrap()
            .consecutive_limits,
        1
    );
    login(root, "two", "access-a");
    let changed = refresh(&app, "claude", false);
    assert!(changed.snapshot.is_none() && changed.paused_until.is_none());
    assert_eq!(changed.source, SnapshotSource::None);
    let other_org = AtEndpoint::new(&storage, root, "claude");
    other_org.respond(429, &[], "");
    assert_empty(refresh(&service(&storage, vec![other_org]), "claude", true));
    fs::remove_file(root.join(".claude.json")).unwrap();
    let unknown = AtEndpoint::new(&storage, root, "claude");
    let unresolved = service(&storage, vec![unknown.clone()]);
    assert!(unresolved.state().providers["claude"].snapshot.is_none());
    unknown.respond(200, &[], SUCCESS);
    assert_eq!(
        refresh(&unresolved, "claude", true).source,
        SnapshotSource::Live
    );
    unknown.respond(429, &[], "");
    assert_empty(refresh(&unresolved, "claude", true));
    assert!(storage
        .load_snapshot_for_identity("claude", CacheIdentity::Resolved(&original))
        .unwrap()
        .is_some());
}

#[test]
fn consecutive_limits_respect_longer_server_wait_and_safe_arithmetic() {
    let now = Utc::now();
    let mut previous = None;
    for minutes in [5, 10, 20, 40, 60, 60] {
        let limit = next_rate_limit(now, Some(60), previous);
        assert_eq!(limit.retry_at, now + Duration::minutes(minutes));
        previous = Some(limit);
    }
    assert_eq!(
        next_rate_limit(now, Some(5400), previous).retry_at,
        now + Duration::minutes(90)
    );
    for header in [Some(0), Some(u64::MAX), None] {
        assert_eq!(
            next_rate_limit(now, header, None).retry_at,
            now + Duration::minutes(5)
        );
    }
}

#[test]
fn in_flight_limit_cannot_bind_to_a_replacement_login() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    let directory = tempdir().unwrap();
    let root = directory.path();
    login(root, "one", "access-a");
    let storage = Arc::new(Storage::open(&root.join("usage.db")).unwrap());
    let provider = AtEndpoint::new(&storage, root, "claude");
    let app = service(&storage, vec![provider.clone()]);
    provider.respond(200, &[], SUCCESS);
    assert_eq!(refresh(&app, "claude", true).source, SnapshotSource::Live);
    let original = provider.key();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    *provider.base.lock().unwrap() = format!("http://{}", listener.local_addr().unwrap());
    let home = root.to_owned();
    let worker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // The bounded credential reload will see a closed endpoint, not a second 429.
        drop(listener);
        let mut request = [0; 4096];
        let _ = stream.read(&mut request).unwrap();
        login(&home, "one", "access-b");
        stream
            .write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
    });
    let result = refresh(&app, "claude", true);
    worker.join().unwrap();
    assert!(result.error.is_some());
    assert!(result.snapshot.is_none() && result.paused_until.is_none());
    assert!(storage.load_claude_rate_limit(&original).unwrap().is_none());
    assert!(storage
        .load_claude_rate_limit(&provider.key())
        .unwrap()
        .is_none());
}

#[test]
fn token_endpoint_wait_precedes_credential_renewal() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    login(root, "one", "access-a");
    let path = root.join(".credentials.json");
    let expired = credential_json("access-a", "refresh-a", "max").replace("4102444800000", "1");
    fs::write(&path, &expired).unwrap();
    let storage = Arc::new(Storage::open(&root.join("usage.db")).unwrap());
    let provider = AtEndpoint::new(&storage, root, "claude");
    provider.respond(429, &[("Retry-After", "5400")], "");
    let app = service(&storage, vec![provider]);
    let limited = refresh(&app, "claude", true);
    assert!(limited.snapshot.unwrap().notices[0]
        .message
        .contains("90 minutes"));
    let again = refresh(&app, "claude", true);
    assert!(again.error.is_none() && !again.stale);
    assert_eq!(again.paused_until, limited.paused_until);
    assert_eq!(fs::read_to_string(path).unwrap(), expired);
}

#[test]
fn unresolved_card_rechecks_discovered_organization_before_reusing_a_wait() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    let storage = Arc::new(Storage::open(&root.join("usage.db")).unwrap());
    // Discovery ran before the account was available. The same runtime later sees it.
    let provider = AtEndpoint::new(&storage, root, "claude");
    let app = service(&storage, vec![provider.clone()]);
    login(root, "one", "unchanged");
    provider.respond(429, &[("Retry-After", "5400")], "");
    let initial = refresh(&app, "claude", true);
    assert!(initial.snapshot.unwrap().notices[0]
        .message
        .contains("90 minutes"));
    login(root, "two", "unchanged");
    provider.respond(429, &[], "");
    let second = refresh(&app, "claude", false);
    assert!(second.paused_until.unwrap() < initial.paused_until.unwrap());
    assert_eq!(
        second.snapshot.unwrap().notices[0].message,
        "Retrying in about 5 minutes"
    );
    login(root, "three", "unchanged");
    provider.respond(200, &[], SUCCESS);
    let live = refresh(&app, "claude", true);
    assert_eq!(live.source, SnapshotSource::Live);
    assert!(live.paused_until.is_none());
    provider.respond(429, &[], "");
    let paused = refresh(&app, "claude", true);
    assert!(!paused.stale);
    assert!(paused.snapshot.unwrap().quotas.is_empty());
}

#[test]
fn timed_out_claude_success_cannot_replace_the_last_published_limits() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
        time::Duration as Wait,
    };

    let directory = tempdir().unwrap();
    let root = directory.path();
    login(root, "one", "access-a");
    let storage = Arc::new(Storage::open(&root.join("usage.db")).unwrap());
    let provider = AtEndpoint::new(&storage, root, "claude");
    let app = Arc::new(ProviderService::with_refresh_timeout(
        Arc::new(ProviderRegistry::new(vec![provider.clone()]).unwrap()),
        storage.clone(),
        Wait::from_secs(1),
    ));
    provider.respond(200, &[], SUCCESS);
    let good = refresh(&app, "claude", true).snapshot.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    *provider.base.lock().unwrap() = format!("http://{}", listener.local_addr().unwrap());
    let (release, gate) = mpsc::channel();
    let worker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 4096];
        let _ = stream.read(&mut request).unwrap();
        gate.recv_timeout(Wait::from_secs(5)).unwrap();
        let body = r#"{"seven_day":{"utilization":88,"resets_at":"2099-01-01T00:00:00Z"}}"#;
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    let timeout = refresh(&app, "claude", true);
    assert_eq!(
        timeout.error.as_deref(),
        Some("Provider refresh timed out.")
    );
    let mut drained = app.subscribe_refresh_schedule();
    release.send(()).unwrap();
    tauri::async_runtime::block_on(async {
        tokio::time::timeout(Wait::from_secs(5), drained.changed())
            .await
            .unwrap()
            .unwrap();
    });
    worker.join().unwrap();
    provider.respond(429, &[], "limited");
    let paused = refresh(&app, "claude", true);
    assert!(paused.stale && paused.error.is_none());
    let kept = paused.snapshot.unwrap();
    assert_eq!(kept.quotas, good.quotas[1..]);
    assert_eq!(kept.refreshed_at, good.refreshed_at);
}

#[test]
fn rejected_claude_response_cannot_seed_a_later_pause() {
    let directory = tempdir().unwrap();
    let root = directory.path();
    login(root, "one", "access-a");
    let storage = Arc::new(Storage::open(&root.join("usage.db")).unwrap());
    let mut provider = AtEndpoint::new(&storage, root, "claude");
    // A response containing both session and weekly fails validation as a whole.
    Arc::get_mut(&mut provider)
        .unwrap()
        .runtime
        .definition
        .metrics
        .retain(|metric| metric.id != "claude.session");
    let app = service(&storage, vec![provider.clone()]);
    provider.respond(200, &[], SUCCESS);
    let rejected = refresh(&app, "claude", true);
    assert_eq!(
        rejected.error_kind,
        Some(crate::models::ProviderErrorKind::Internal)
    );
    provider.respond(429, &[], "");
    let paused = refresh(&app, "claude", true);
    assert!(!paused.stale && paused.error.is_none());
    assert!(paused.snapshot.unwrap().quotas.is_empty());
}
