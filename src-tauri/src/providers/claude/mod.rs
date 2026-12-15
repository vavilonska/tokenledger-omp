mod accounts;
pub mod auth;
mod client;
mod local_usage;
mod mapper;
mod pause;

pub(crate) use pause::update_cached_view;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use chrono::Utc;
use reqwest::StatusCode;
use thiserror::Error;

use crate::{
    models::{
        MetricDefinition, MetricSection, ProviderDefinition, ProviderLink, ProviderNotice,
        ProviderNoticeTone, ProviderSnapshot, UsagePeriodSelection,
    },
    pricing::PricingStore,
    storage::Storage,
};

pub(crate) fn definition() -> ProviderDefinition {
    definition_for("claude", "Claude", true)
}

fn definition_for(id: &str, display_name: &str, fallback_enabled: bool) -> ProviderDefinition {
    let mut definition = ProviderDefinition {
        id: "claude".into(),
        display_name: display_name.into(),
        short_name: "Cl".into(),
        fallback_enabled,
        local_usage_source_note: Some("From your Claude usage history (estimated)".into()),
        links: vec![
            ProviderLink::new("Status", "https://status.anthropic.com/"),
            ProviderLink::new("Dashboard", "https://claude.ai/settings/usage"),
        ],
        metrics: vec![
            MetricDefinition::quota(
                "claude.session",
                "Session",
                "session",
                true,
                true,
                MetricSection::AlwaysVisible,
                true,
                "S",
            ),
            MetricDefinition::quota(
                "claude.weekly",
                "Weekly",
                "weekly",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "W",
            ),
            MetricDefinition::quota(
                "claude.sonnet",
                "Sonnet",
                "sonnet",
                false,
                false,
                MetricSection::OnDemand,
                false,
                "Sn",
            ),
            MetricDefinition::quota(
                "claude.fable",
                "Fable",
                "fable",
                false,
                false,
                MetricSection::OnDemand,
                false,
                "F",
            ),
            MetricDefinition::quota_or_value(
                "claude.extra",
                "Extra Usage",
                "extra",
                true,
                MetricSection::AlwaysVisible,
                false,
                "E",
            ),
            MetricDefinition::trend("claude.trend"),
            MetricDefinition::usage(
                "claude.today",
                "Today",
                UsagePeriodSelection::Today,
                MetricSection::OnDemand,
                "T",
            ),
            MetricDefinition::usage(
                "claude.yesterday",
                "Yesterday",
                UsagePeriodSelection::Yesterday,
                MetricSection::OnDemand,
                "Y",
            ),
            MetricDefinition::usage(
                "claude.last30",
                "Last 30 Days",
                UsagePeriodSelection::Last30Days,
                MetricSection::OnDemand,
                "M",
            ),
        ],
    };
    if id != "claude" {
        definition.id = id.into();
        for metric in &mut definition.metrics {
            if let Some(suffix) = metric.id.strip_prefix("claude.") {
                metric.id = format!("{id}.{suffix}");
            }
            metric.default_pinned = false;
        }
    }
    definition
}

use self::{
    auth::{
        load_candidates, oauth_config, ClaudeCredential, ClaudeCredentialGeneration,
        ClaudeCredentialScope,
    },
    client::ClaudeClient,
    local_usage::scan_local_usage,
    mapper::map_usage,
    pause::LiveUsageState,
};
use crate::providers::{
    log_usage::scan_or_cached_usage, CacheIdentity, ProviderError, ProviderRefresh,
};

#[derive(Debug, Error)]
pub enum ClaudeError {
    #[error("Not logged in. Run `claude` to authenticate.")]
    NotLoggedIn,
    #[error(
        "Claude Desktop login found, but its macOS-only encrypted session cannot be reused safely. Run `claude` in a terminal and sign in once."
    )]
    DesktopAppOnly,
    #[error("Your Claude session expired. Run `claude` to sign in again.")]
    SessionExpired,
    #[error("Your Claude token expired. Run `claude` to sign in again.")]
    TokenExpired,
    #[error("Claude OAuth settings contain an invalid URL.")]
    InvalidOAuthUrl,
    #[error("Refreshed Claude credentials could not be saved.")]
    AuthWrite,
    #[error("Claude login changed during refresh. Refresh again.")]
    CredentialsChanged,
    #[error("The Claude account changed while TokenLedger OMP was running. Restart TokenLedger OMP to reconnect it safely.")]
    AccountChanged,
    #[error("Claude usage request failed (HTTP {0}).")]
    RequestFailed(u16),
    #[error("Claude live usage is rate limited.")]
    RateLimited(Option<u64>),
    #[error("Claude refresh state is unavailable.")]
    RefreshStateUnavailable,
    #[error("Claude returned an invalid usage response.")]
    InvalidResponse,
    #[error("Could not connect to Claude. Check your internet connection.")]
    ConnectionFailed,
    #[error("Local Claude usage logs could not be processed.")]
    LocalUsage,
    #[error("Claude account settings could not be loaded.")]
    AccountStore(#[from] crate::storage::StorageError),
}

pub struct ClaudeProvider {
    definition: ProviderDefinition,
    credential_scope: ClaudeCredentialScope,
    account_identity: Option<String>,
    log_roots: Vec<PathBuf>,
    include_standard_logs: bool,
    include_pi: bool,
    storage: Arc<Storage>,
    pricing: Arc<PricingStore>,
    client: ClaudeClient,
    live_usage: Mutex<LiveUsageState>,
}

struct ClaudeRuntimeConfig {
    definition: ProviderDefinition,
    credential_scope: ClaudeCredentialScope,
    account_identity: Option<String>,
    log_roots: Vec<PathBuf>,
    include_standard_logs: bool,
    include_pi: bool,
}

pub(crate) fn runtimes(
    storage: Arc<Storage>,
    pricing: Arc<PricingStore>,
) -> Result<Vec<Arc<dyn crate::providers::UsageProvider>>, ClaudeError> {
    let discovery = accounts::discover(&storage)?;
    let client = ClaudeClient::new()?;
    Ok(runtime_configs(discovery)
        .into_iter()
        .map(|config| {
            Arc::new(ClaudeProvider::new_scoped(
                config,
                storage.clone(),
                pricing.clone(),
                client.clone(),
            )) as Arc<dyn crate::providers::UsageProvider>
        })
        .collect())
}

fn runtime_configs(discovery: accounts::ClaudeAccountDiscovery) -> Vec<ClaudeRuntimeConfig> {
    let mut configs = Vec::new();
    // A bare-ID account that moved to a config dir is still the `claude` card, so it replaces the
    // empty default-login placeholder instead of colliding with a second runtime of the same ID.
    let has_bare_scoped_account = discovery
        .accounts
        .iter()
        .any(|account| account.id == "claude");
    if let Some(account) = discovery.default_account {
        configs.push(ClaudeRuntimeConfig {
            definition: definition_for(&account.id, &account.display_name, true),
            credential_scope: ClaudeCredentialScope::Standard,
            account_identity: Some(account.identity),
            log_roots: account.log_roots,
            include_standard_logs: true,
            include_pi: true,
        });
    } else if !has_bare_scoped_account {
        configs.push(ClaudeRuntimeConfig {
            definition: definition(),
            credential_scope: ClaudeCredentialScope::Standard,
            account_identity: None,
            log_roots: Vec::new(),
            include_standard_logs: true,
            include_pi: true,
        });
    }
    for account in discovery.accounts {
        configs.push(ClaudeRuntimeConfig {
            definition: definition_for(&account.id, &account.display_name, false),
            credential_scope: account.credential_scope,
            account_identity: Some(account.identity),
            log_roots: account.log_roots,
            include_standard_logs: false,
            include_pi: false,
        });
    }
    configs
}

impl ClaudeProvider {
    fn new_scoped(
        config: ClaudeRuntimeConfig,
        storage: Arc<Storage>,
        pricing: Arc<PricingStore>,
        client: ClaudeClient,
    ) -> Self {
        Self {
            definition: config.definition,
            credential_scope: config.credential_scope,
            account_identity: config.account_identity,
            log_roots: config.log_roots,
            include_standard_logs: config.include_standard_logs,
            include_pi: config.include_pi,
            storage,
            pricing,
            client,
            live_usage: Mutex::new(LiveUsageState::default()),
        }
    }

    fn provider_id(&self) -> &str {
        &self.definition.id
    }

    fn refresh_inner(&self, force: bool) -> Result<ProviderRefresh, ProviderError> {
        oauth_config()
            .and_then(|config| self.refresh_inner_with_config(&config, force))
            .map_err(|error| self.provider_error(error))
    }

    fn refresh_inner_with_config(
        &self,
        config: &auth::ClaudeOAuthConfig,
        force: bool,
    ) -> Result<ProviderRefresh, ClaudeError> {
        let mut credential_reloads_remaining = 1;
        loop {
            let identity = self.observed_identity()?;
            let result = self.refresh_inner_once(config, force, identity.as_deref());
            if self.observed_identity()? != identity {
                return Err(ClaudeError::CredentialsChanged);
            }
            match result {
                Err(ClaudeError::CredentialsChanged) if credential_reloads_remaining > 0 => {
                    credential_reloads_remaining -= 1;
                    crate::app_info!(
                        "auth:claude",
                        "credential source changed during refresh; reloading current login"
                    );
                }
                result => return result,
            }
        }
    }

    fn refresh_inner_once(
        &self,
        config: &auth::ClaudeOAuthConfig,
        force: bool,
        identity: Option<&str>,
    ) -> Result<ProviderRefresh, ClaudeError> {
        let candidates = load_candidates(&self.credential_scope);
        if candidates.is_empty() {
            crate::app_info!("auth:claude", "no reusable CLI credentials found");
            return Err(
                if matches!(self.credential_scope, ClaudeCredentialScope::Standard)
                    && auth::has_desktop_app_data()
                {
                    ClaudeError::DesktopAppOnly
                } else {
                    ClaudeError::NotLoggedIn
                },
            );
        }
        crate::app_debug!(
            "auth:claude",
            "credential candidates loaded ({})",
            candidates.len()
        );
        let now = Utc::now();
        let mut credential_generation = ClaudeCredentialGeneration::from_candidates(&candidates);
        let mut last_auth_error = None;
        for mut credential in candidates {
            match self.refresh_candidate(
                &mut credential,
                config,
                now,
                identity,
                &mut credential_generation,
                force,
            ) {
                Ok(snapshot) => return Ok(snapshot),
                Err(error @ (ClaudeError::SessionExpired | ClaudeError::TokenExpired)) => {
                    last_auth_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_auth_error.unwrap_or(ClaudeError::NotLoggedIn))
    }

    fn observed_identity(&self) -> Result<Option<String>, ClaudeError> {
        let current = accounts::identity_for_scope(&self.credential_scope);
        if self.account_identity.is_some() && self.account_identity != current {
            return Err(ClaudeError::AccountChanged);
        }
        Ok(current)
    }

    fn refresh_candidate(
        &self,
        credential: &mut ClaudeCredential,
        config: &auth::ClaudeOAuthConfig,
        now: chrono::DateTime<Utc>,
        identity: Option<&str>,
        credential_generation: &mut ClaudeCredentialGeneration,
        force: bool,
    ) -> Result<ProviderRefresh, ClaudeError> {
        let mut live = self
            .live_usage
            .lock()
            .map_err(|_| ClaudeError::RefreshStateUnavailable)?;
        let cache_key = |generation: &ClaudeCredentialGeneration, candidate: &ClaudeCredential| {
            generation.cache_key(candidate, self.provider_id(), identity.unwrap_or_default())
        };
        live.bind(self, cache_key(credential_generation, credential));
        let mut warnings = Vec::new();
        let usage = scan_or_cached_usage(
            &self.storage,
            self.provider_id(),
            live.identity(self),
            "Claude",
            || {
                scan_local_usage(
                    &self.storage,
                    now,
                    &self.pricing.current(),
                    self.provider_id(),
                    identity,
                    local_usage::UsageSources {
                        configured_roots: &self.log_roots,
                        include_standard_roots: self.include_standard_logs,
                        include_pi: self.include_pi,
                    },
                )
            },
            &mut warnings,
        );

        let mut snapshot = ProviderSnapshot {
            provider_id: self.provider_id().into(),
            plan: plan_name(credential),
            quotas: Vec::new(),
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage,
            warnings,
            refreshed_at: now,
        };
        if !credential.has_profile_scope() {
            if !credential.inference_only {
                snapshot.warnings.push(
                    "Re-login for live usage. Run `claude` and sign in again to restore subscription limits."
                        .into(),
                );
            }
            return Ok(live.result(snapshot, None));
        }

        let mut renew = credential.needs_refresh(now.timestamp_millis());
        let mut retry_auth = true;
        loop {
            let now = Utc::now();
            if let Some(deadline) = live.cached_until(self, now, force) {
                self.check_generation(credential_generation, identity)?;
                return Ok(live.cached_refresh(self, snapshot, deadline, now));
            }

            // Both OAuth endpoints can throttle. Check the binding again before recording
            // either a wait or a successful read, including after an intentional rotation.
            let response = if renew {
                match refresh_credential(
                    &self.client,
                    credential,
                    config,
                    now,
                    &mut snapshot.warnings,
                    credential_generation,
                    &self.credential_scope,
                ) {
                    Ok(()) => {
                        live.bind(self, cache_key(credential_generation, credential));
                        renew = false;
                        continue;
                    }
                    Err(error) => Err(error),
                }
            } else {
                let token = credential.access_token().ok_or(ClaudeError::TokenExpired)?;
                self.client.fetch_usage(token, config)
            };
            self.check_generation(credential_generation, identity)?;
            let now = Utc::now();
            let (status, body, _) = match response {
                Err(ClaudeError::RateLimited(retry_after)) => {
                    let deadline = live.record_limit(self, now, retry_after);
                    return Ok(live.cached_refresh(self, snapshot, deadline, now));
                }
                other => other?,
            };
            if retry_auth && matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                retry_auth = false;
                renew = true;
                continue;
            }
            let mapped = map_usage(status, &body, &credential.oauth)?;
            snapshot.plan = mapped.plan;
            snapshot.quotas = mapped.quotas;
            snapshot.value_metrics = mapped.value_metrics;
            snapshot.refreshed_at = now;
            return Ok(live.result(snapshot, None));
        }
    }

    fn check_generation(
        &self,
        expected: &ClaudeCredentialGeneration,
        identity: Option<&str>,
    ) -> Result<(), ClaudeError> {
        if self.observed_identity()?.as_deref() != identity
            || auth::credential_generation(&self.credential_scope) != *expected
        {
            return Err(ClaudeError::CredentialsChanged);
        }
        Ok(())
    }

    fn provider_error(&self, error: ClaudeError) -> ProviderError {
        use crate::models::ProviderErrorKind as Kind;

        let kind = match error {
            ClaudeError::NotLoggedIn
            | ClaudeError::DesktopAppOnly
            | ClaudeError::SessionExpired
            | ClaudeError::TokenExpired
            | ClaudeError::CredentialsChanged
            | ClaudeError::AccountChanged => Kind::Authentication,
            ClaudeError::InvalidOAuthUrl | ClaudeError::InvalidResponse => Kind::InvalidResponse,
            ClaudeError::AuthWrite => Kind::CredentialStorage,
            ClaudeError::RateLimited(_) | ClaudeError::RequestFailed(429) => Kind::RateLimited,
            ClaudeError::RequestFailed(_) | ClaudeError::ConnectionFailed => Kind::Network,
            ClaudeError::LocalUsage => Kind::LocalData,
            ClaudeError::AccountStore(_) | ClaudeError::RefreshStateUnavailable => Kind::Internal,
        };
        let error = ProviderError::from_display(kind, error);
        if kind == Kind::Authentication
            || !self.live_usage.lock().is_ok_and(|state| state.published)
        {
            error.without_snapshot()
        } else {
            error
        }
    }
}

fn rate_limit_notice(retry_seconds: u64, showing_stale_limits: bool) -> ProviderNotice {
    let retry = if retry_seconds == 0 {
        "Ready to retry".to_owned()
    } else {
        format!("Retrying in about {}", retry_minutes(retry_seconds))
    };
    ProviderNotice {
        id: "rateLimited".into(),
        title: "Live usage paused".into(),
        message: if showing_stale_limits {
            format!("Showing the last successful limits · {retry}")
        } else {
            retry
        },
        tone: ProviderNoticeTone::Warning,
    }
}

fn retry_minutes(retry_seconds: u64) -> String {
    let minutes = retry_seconds.div_ceil(60);
    format!(
        "{minutes} {}",
        if minutes == 1 { "minute" } else { "minutes" }
    )
}

fn refresh_credential(
    client: &ClaudeClient,
    credential: &mut ClaudeCredential,
    config: &auth::ClaudeOAuthConfig,
    now: chrono::DateTime<Utc>,
    warnings: &mut Vec<String>,
    credential_generation: &mut ClaudeCredentialGeneration,
    credential_scope: &ClaudeCredentialScope,
) -> Result<(), ClaudeError> {
    let refresh_token = credential
        .oauth
        .refresh_token
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or(ClaudeError::TokenExpired)?;
    let refreshed = client.refresh_token(refresh_token, config)?;
    match credential.update_and_save(
        refreshed.access_token,
        refreshed.refresh_token,
        refreshed.expires_in,
        now.timestamp_millis(),
        credential_generation,
        credential_scope,
    ) {
        Ok(true) => {
            *credential_generation = credential_generation
                .replacing(credential)
                .ok_or(ClaudeError::CredentialsChanged)?;
        }
        Ok(false) => {}
        Err(ClaudeError::CredentialsChanged) => return Err(ClaudeError::CredentialsChanged),
        Err(_) => {
            crate::app_error!(
                "auth:claude",
                "failed to persist rotated credentials; using them for this session only"
            );
            warnings.push(
                "The refreshed Claude login is active for this session but could not be saved."
                    .into(),
            );
        }
    }
    Ok(())
}

fn plan_name(credential: &ClaudeCredential) -> Option<String> {
    credential.oauth.subscription_type.as_ref().map(|value| {
        let mut chars = value.chars();
        chars
            .next()
            .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
            .unwrap_or_default()
    })
}

impl crate::providers::UsageProvider for ClaudeProvider {
    fn definition(&self) -> ProviderDefinition {
        self.definition.clone()
    }

    fn has_local_credentials(&self) -> bool {
        auth::has_local_credentials(&self.credential_scope)
    }

    fn cache_identity(&self) -> CacheIdentity<'_> {
        // The account alone does not identify the active login. Resolve and check credentials
        // on the refresh worker, never on the startup thread or through a wildcard query.
        CacheIdentity::Unavailable
    }

    fn uses_snapshot_cache(&self) -> bool {
        self.account_identity.is_some()
    }

    fn joins_active_refresh(&self) -> bool {
        true
    }

    fn can_reuse_paused_view(&self) -> bool {
        let Ok(Some(identity)) = self.observed_identity() else {
            return false;
        };
        let candidates = load_candidates(&self.credential_scope);
        let generation = ClaudeCredentialGeneration::from_candidates(&candidates);
        let matches = self.live_usage.lock().is_ok_and(|live| {
            candidates.iter().any(|credential| {
                credential.has_profile_scope()
                    && live.published_for(&generation.cache_key(
                        credential,
                        self.provider_id(),
                        &identity,
                    ))
            })
        });
        matches
            && self
                .observed_identity()
                .is_ok_and(|current| current.as_ref() == Some(&identity))
    }

    fn accept_refresh(&self, refresh: &ProviderRefresh) {
        if let Ok(mut live) = self.live_usage.lock() {
            live.accept(self, refresh);
        }
    }

    fn supports_account_names(&self) -> bool {
        true
    }

    fn account_identity(&self) -> Option<&str> {
        self.account_identity.as_deref()
    }

    fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
        self.refresh_for_service().map(|refresh| refresh.snapshot)
    }

    fn refresh_for_service(&self) -> Result<ProviderRefresh, ProviderError> {
        self.refresh_inner(true)
    }

    fn refresh_when_due(&self) -> Result<ProviderRefresh, ProviderError> {
        self.refresh_inner(false)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{Read, Write},
        net::TcpListener,
        sync::{mpsc, Arc},
        thread,
        time::Duration as StdDuration,
    };

    use tempfile::tempdir;

    use crate::{models::ProviderNoticeTone, pricing::PricingStore, storage::Storage};

    use super::{
        accounts::{self, ClaudeAccount, ClaudeAccountDiscovery},
        auth::{ClaudeCredentialScope, ClaudeOAuthConfig},
        client::ClaudeClient,
        definition, definition_for, rate_limit_notice, runtime_configs, ClaudeError,
        ClaudeProvider, ClaudeRuntimeConfig,
    };

    fn credential_json(access: &str, refresh: &str, plan: &str) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{access}","refreshToken":"{refresh}","expiresAt":4102444800000,"subscriptionType":"{plan}","scopes":["user:profile"]}}}}"#
        )
    }

    fn write_http_response(stream: &mut impl Write, utilization: u8) {
        let body = format!(
            r#"{{"five_hour":{{"utilization":{utilization},"resets_at":"2099-01-01T00:00:00Z"}}}}"#
        );
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }

    #[test]
    fn account_definition_has_isolated_provider_and_metric_ids() {
        let definition = definition_for("claude@1234abcd", "Claude — Work", false);

        assert_eq!(definition.id, "claude@1234abcd");
        assert_eq!(definition.display_name, "Claude — Work");
        assert!(!definition.fallback_enabled);
        assert!(definition
            .metrics
            .iter()
            .all(|metric| metric.id.starts_with("claude@1234abcd.")));
        assert!(definition
            .metrics
            .iter()
            .all(|metric| !metric.default_pinned));
    }

    #[test]
    fn bare_account_in_a_config_dir_replaces_the_empty_default_placeholder() {
        let configs = runtime_configs(ClaudeAccountDiscovery {
            default_account: None,
            accounts: vec![ClaudeAccount {
                id: "claude".into(),
                display_name: "Claude".into(),
                label: Some("Personal".into()),
                identity: "identity-a".into(),
                credential_scope: ClaudeCredentialScope::ConfigDir {
                    path: "account-a".into(),
                    keychain_literal: "account-a".into(),
                },
                log_roots: vec!["account-a".into()],
            }],
        });

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].definition.id, "claude");
        assert!(matches!(
            &configs[0].credential_scope,
            ClaudeCredentialScope::ConfigDir { .. }
        ));
        assert!(!configs[0].include_standard_logs);
        assert!(!configs[0].include_pi);
    }

    #[test]
    fn swapped_accounts_keep_their_ids_while_sources_change() {
        let configs = runtime_configs(ClaudeAccountDiscovery {
            default_account: Some(ClaudeAccount {
                id: "claude@1234abcd".into(),
                display_name: "Claude — Work".into(),
                label: Some("Work".into()),
                identity: "identity-b".into(),
                credential_scope: ClaudeCredentialScope::Standard,
                log_roots: Vec::new(),
            }),
            accounts: vec![ClaudeAccount {
                id: "claude".into(),
                display_name: "Claude".into(),
                label: Some("Personal".into()),
                identity: "identity-a".into(),
                credential_scope: ClaudeCredentialScope::ConfigDir {
                    path: "account-a".into(),
                    keychain_literal: "account-a".into(),
                },
                log_roots: vec!["account-a".into()],
            }],
        });

        assert_eq!(
            configs
                .iter()
                .map(|config| config.definition.id.as_str())
                .collect::<Vec<_>>(),
            ["claude@1234abcd", "claude"]
        );
        assert!(matches!(
            &configs[0].credential_scope,
            ClaudeCredentialScope::Standard
        ));
        assert!(matches!(
            &configs[1].credential_scope,
            ClaudeCredentialScope::ConfigDir { .. }
        ));
    }

    #[test]
    fn rate_limit_notice_distinguishes_empty_and_stale_live_usage() {
        let empty = rate_limit_notice(301, false);
        assert_eq!(empty.title, "Live usage paused");
        assert_eq!(empty.message, "Retrying in about 6 minutes");
        assert_eq!(empty.tone, ProviderNoticeTone::Warning);

        let stale = rate_limit_notice(60, true);
        assert_eq!(
            stale.message,
            "Showing the last successful limits · Retrying in about 1 minute"
        );
    }

    mod pause_tests;

    #[test]
    fn login_changed_during_usage_request_is_not_published_under_the_old_card() {
        let directory = tempdir().unwrap();
        let account_root = directory.path().join("account");
        fs::create_dir_all(&account_root).unwrap();
        let credential_path = account_root.join(".credentials.json");
        let identity_path = account_root.join(".claude.json");
        fs::write(
            &credential_path,
            credential_json("account-a", "refresh-a", "pro"),
        )
        .unwrap();
        fs::write(
            &identity_path,
            r#"{"oauthAccount":{"accountUuid":"account-a"}}"#,
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (first_request_tx, first_request_rx) = mpsc::sync_channel(0);
        let (first_response_tx, first_response_rx) = mpsc::sync_channel(0);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 4096];
            let length = stream.read(&mut bytes).unwrap();
            let request = String::from_utf8_lossy(&bytes[..length]);
            let authorization = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .and_then(|line| line.split_once(':'))
                .map(|(_, value)| value.trim().to_owned())
                .unwrap();
            first_request_tx.send(()).unwrap();
            first_response_rx.recv().unwrap();
            write_http_response(&mut stream, 25);
            authorization
        });

        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let pricing = Arc::new(
            PricingStore::new_without_refresh_for_test(directory.path().join("pricing")).unwrap(),
        );
        let credential_scope = ClaudeCredentialScope::ConfigDir {
            path: account_root.clone(),
            keychain_literal: account_root.to_string_lossy().into_owned(),
        };
        let provider = Arc::new(ClaudeProvider::new_scoped(
            ClaudeRuntimeConfig {
                definition: definition(),
                account_identity: accounts::identity_for_scope(&credential_scope),
                credential_scope,
                log_roots: vec![account_root],
                include_standard_logs: false,
                include_pi: false,
            },
            storage,
            pricing,
            ClaudeClient::new().unwrap(),
        ));
        let config = ClaudeOAuthConfig {
            usage_url: format!("{base}/usage"),
            refresh_url: format!("{base}/token"),
            client_id: "test-client".into(),
        };
        let refresh = thread::spawn(move || provider.refresh_inner_with_config(&config, true));

        first_request_rx
            .recv_timeout(StdDuration::from_secs(2))
            .unwrap();
        fs::write(
            &credential_path,
            credential_json("account-b", "refresh-b", "max"),
        )
        .unwrap();
        fs::write(
            &identity_path,
            r#"{"oauthAccount":{"accountUuid":"account-b"}}"#,
        )
        .unwrap();
        first_response_tx.send(()).unwrap();

        let result = refresh.join().unwrap();
        let authorization = server.join().unwrap();
        assert!(matches!(result, Err(ClaudeError::AccountChanged)));
        assert_eq!(authorization, "Bearer account-a");
    }
}
