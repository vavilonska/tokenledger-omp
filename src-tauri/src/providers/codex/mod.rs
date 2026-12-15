pub mod auth;
pub mod client;
pub mod local_usage;
pub mod mapper;
pub(crate) mod observations;
pub mod reset_claim;

// macOS candidate discovery also reads the user's Keychain.
#[cfg(all(test, not(target_os = "macos")))]
mod receipt_loss_tests;

use std::{fmt, sync::Arc};

use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use thiserror::Error;

use crate::{
    hashing::sha256_hex,
    models::{
        MetricDefinition, MetricSection, ProviderDefinition, ProviderLink, ProviderSnapshot,
        QuotaWindow, UsagePeriodSelection,
    },
    pricing::PricingStore,
    storage::Storage,
};

use self::{
    auth::CodexAuthState, client::CodexClient, local_usage::scan_local_usage, mapper::map_usage,
};
use crate::providers::log_usage::scan_or_cached_usage;

pub(crate) fn definition() -> ProviderDefinition {
    ProviderDefinition {
        id: "codex".into(),
        display_name: "Codex".into(),
        short_name: "Cx".into(),
        fallback_enabled: true,
        local_usage_source_note: Some("From your Codex logs (estimated)".into()),
        links: vec![
            ProviderLink::new("Status", "https://status.openai.com/"),
            ProviderLink::new("Dashboard", "https://chatgpt.com/codex/settings/usage"),
        ],
        metrics: vec![
            MetricDefinition::quota(
                "codex.session",
                "Session",
                "session",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "S",
            ),
            MetricDefinition::quota(
                "codex.weekly",
                "Weekly",
                "weekly",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "W",
            ),
            MetricDefinition::quota(
                "codex.spark",
                "Spark",
                "spark",
                false,
                true,
                MetricSection::OnDemand,
                false,
                "Sp",
            ),
            MetricDefinition::quota(
                "codex.sparkWeekly",
                "Spark Weekly",
                "sparkWeekly",
                false,
                true,
                MetricSection::OnDemand,
                false,
                "SW",
            ),
            MetricDefinition::quota(
                "codex.creditLimit",
                "Credit Limit",
                "creditLimit",
                false,
                true,
                MetricSection::OnDemand,
                false,
                "CL",
            ),
            MetricDefinition::trend("codex.trend"),
            MetricDefinition::usage(
                "codex.sessionCycle",
                "5h plan equiv.",
                UsagePeriodSelection::SessionCycle,
                MetricSection::OnDemand,
                "5$",
            ),
            MetricDefinition::usage(
                "codex.weeklyCycle",
                "Weekly plan equiv.",
                UsagePeriodSelection::WeeklyCycle,
                MetricSection::OnDemand,
                "W$",
            ),
            MetricDefinition::value(
                "codex.credits",
                "Extra Usage",
                "credits",
                true,
                MetricSection::OnDemand,
                false,
                "E",
                None,
            ),
            MetricDefinition::value(
                "codex.rateLimitResets",
                "Rate Limit Resets",
                "rateLimitResets",
                true,
                MetricSection::OnDemand,
                false,
                "R",
                Some("resets"),
            ),
            MetricDefinition::usage(
                "codex.today",
                "Today",
                UsagePeriodSelection::Today,
                MetricSection::OnDemand,
                "T",
            ),
            MetricDefinition::usage(
                "codex.yesterday",
                "Yesterday",
                UsagePeriodSelection::Yesterday,
                MetricSection::OnDemand,
                "Y",
            ),
            MetricDefinition::usage(
                "codex.last30",
                "Last 30 Days",
                UsagePeriodSelection::Last30Days,
                MetricSection::OnDemand,
                "M",
            ),
        ],
    }
}

#[derive(Debug, Error)]
pub enum CodexError {
    #[error("Not logged in. Run `codex` to authenticate.")]
    NotLoggedIn,
    #[error(
        "Subscription usage is unavailable for API-key-only logins. Sign in to Codex with ChatGPT."
    )]
    ApiKeyOnly,
    #[error("Your Codex session expired. Run `codex` to sign in again.")]
    SessionExpired,
    #[error("Codex credentials changed while refreshing. Run `codex` to sign in again.")]
    TokenConflict,
    #[error("Your Codex session was revoked. Run `codex` to sign in again.")]
    TokenRevoked,
    #[error("Your Codex access token expired. Run `codex` to sign in again.")]
    TokenExpired,
    #[error("Codex auth data is invalid. Run `codex` to sign in again.")]
    InvalidAuth,
    #[error("The Codex account changed while usage was refreshing. Refresh again.")]
    AccountChanged,
    #[error("Refreshed Codex credentials could not be saved.")]
    AuthWrite,
    #[error("Codex usage request failed (HTTP {0}).")]
    RequestFailed(u16),
    #[error("Codex returned an invalid usage response.")]
    InvalidResponse,
    #[error("Could not connect to Codex. Check your internet connection.")]
    ConnectionFailed,
    #[error("Local Codex usage logs could not be processed.")]
    LocalUsage,
    #[error("TokenLedger OMP cache is unavailable.")]
    Storage,
}

impl From<crate::storage::StorageError> for CodexError {
    fn from(_: crate::storage::StorageError) -> Self {
        Self::Storage
    }
}

pub struct CodexProvider {
    account_identity: Option<String>,
    storage: Arc<Storage>,
    pricing: Arc<PricingStore>,
    client: CodexClient,
}

enum ReceiptEffect {
    Unproven,
    Missing(DateTime<Utc>),
    // The scan committed either a valid wham point or an explicit gap.
    Journaled,
}

impl CodexProvider {
    pub fn new(storage: Arc<Storage>, pricing: Arc<PricingStore>) -> Result<Self, CodexError> {
        let account_identity = CodexAuthState::observed_account_identity()
            .map(|identity| account_identity_key(&identity));
        if let Some(identity) = account_identity.as_deref() {
            crate::providers::remember_default_account(&storage, "codex", identity)?;
        }
        Ok(Self {
            account_identity,
            storage,
            pricing,
            client: CodexClient::new()?,
        })
    }

    pub fn refresh(&self) -> Result<ProviderSnapshot, CodexError> {
        self.refresh_with_identity(Utc::now)
            .map(|(snapshot, _)| snapshot)
    }

    fn refresh_with_identity(
        &self,
        clock: impl Fn() -> DateTime<Utc>,
    ) -> Result<(ProviderSnapshot, Option<ResetCreditSubject>), CodexError> {
        let now = clock();
        let candidates = CodexAuthState::load_candidates()?;
        crate::app_debug!(
            "auth:codex",
            "credential candidates loaded ({})",
            candidates.len()
        );
        let mut candidates = candidates.into_iter().peekable();
        let mut deferred: Vec<(ResetCreditSubject, DateTime<Utc>)> = Vec::new();
        while let Some(mut auth) = candidates.next() {
            let subject = ResetCreditSubject::from_auth(&auth);
            let identity = subject.as_ref().map(ResetCreditSubject::identity_key);
            let mut receipt = ReceiptEffect::Unproven;
            let result = self.refresh_candidate(&mut auth, now, identity, &clock, &mut receipt);
            // Check at the failure, not after another candidate might have
            // restored the old account. A witnessed switch stays untrusted.
            if matches!(receipt, ReceiptEffect::Unproven)
                && !matches!(result, Ok(_) | Err(CodexError::AccountChanged))
                && auth.request_account_is_current()
            {
                receipt = ReceiptEffect::Missing(clock());
            }
            let new_loss = match receipt {
                ReceiptEffect::Missing(at)
                    if !deferred
                        .iter()
                        .any(|(prior, _)| Some(prior) == subject.as_ref()) =>
                {
                    Some(at)
                }
                _ => None,
            };
            if matches!(
                result,
                Err(CodexError::SessionExpired
                    | CodexError::TokenConflict
                    | CodexError::TokenRevoked
                    | CodexError::TokenExpired)
            ) && candidates.peek().is_some()
            {
                if let (Some(subject), Some(at)) = (subject, new_loss) {
                    deferred.push((subject, at));
                }
                continue;
            }

            // Coalesce proven failures by pool. Merely starting a retry with
            // the same credentials proves nothing about its final receipt.
            if let (Some(id), Some(at)) = (identity, new_loss) {
                self.record_wham_loss(id, at);
            }
            for (prior, at) in deferred {
                if !matches!(receipt, ReceiptEffect::Journaled) || Some(&prior) != subject.as_ref()
                {
                    self.record_wham_loss(prior.identity_key(), at);
                }
            }
            return result.map(|snapshot| (snapshot, subject));
        }
        Err(CodexError::NotLoggedIn)
    }

    fn record_wham_loss(&self, id: &str, at: DateTime<Utc>) {
        if self
            .storage
            .codex_refresh(|db| {
                // Only a prior successful receipt establishes a baseline for
                // this pool. A failed first request must not create an owner.
                let known = db
                    .prepare(
                        "SELECT 1 FROM quota_coverage WHERE identity_key=?1
                     AND source='wham' AND through_ms IS NOT NULL",
                    )?
                    .exists([id])?;
                if known {
                    observations::wham_loss(db, id, at.timestamp_millis())?;
                }
                Ok(())
            })
            .is_err()
        {
            crate::app_warn!("plugin:codex", "could not persist missing usage receipt");
        }
    }

    fn ensure_candidate_identity(
        auth: &CodexAuthState,
        expected: Option<&str>,
    ) -> Result<(), CodexError> {
        let observed = auth
            .account_identity()
            .map(|identity| account_identity_key(&identity));
        validate_account_identity(expected, observed.as_deref())
    }

    fn ensure_candidate_source_current(
        auth: &CodexAuthState,
        expected: Option<&str>,
    ) -> Result<(), CodexError> {
        let current = auth.reload().map_err(|_| CodexError::AccountChanged)?;
        Self::ensure_candidate_identity(&current, expected)
    }

    fn refresh_candidate(
        &self,
        auth: &mut CodexAuthState,
        now: DateTime<Utc>,
        account_identity: Option<&str>,
        clock: &impl Fn() -> DateTime<Utc>,
        receipt: &mut ReceiptEffect,
    ) -> Result<ProviderSnapshot, CodexError> {
        let mut warnings = Vec::new();

        if auth.needs_refresh(now) {
            if let Ok(live) = auth.reload() {
                Self::ensure_candidate_identity(&live, account_identity)?;
                *auth = live;
            }
        }
        if auth.needs_refresh(now) {
            self.refresh_access_token(auth, receipt, now, &mut warnings)?;
            Self::ensure_candidate_identity(auth, account_identity)?;
        }

        let mut response = self
            .client
            .fetch_usage(&auth.access_token, auth.account_id.as_deref())?;
        if matches!(
            response.status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ) {
            self.refresh_access_token(auth, receipt, now, &mut warnings)?;
            Self::ensure_candidate_identity(auth, account_identity)?;
            response = self
                .client
                .fetch_usage(&auth.access_token, auth.account_id.as_deref())?;
        }
        let observed_at = clock();
        let reset_credits = if response.status.is_success() {
            self.client
                .fetch_reset_credits(&auth.access_token, auth.account_id.as_deref())
                .ok()
        } else {
            None
        };
        let mapped = map_usage(&response, reset_credits.as_ref(), observed_at)?;
        // Reject a switched credential source before the scan persists quota evidence.
        Self::ensure_candidate_source_current(auth, account_identity)?;
        let live = mapper::observed_week(&response, observed_at, auth.account_id.as_deref());
        let pricing = self.pricing.current();
        let usage = scan_or_cached_usage(
            &self.storage,
            "codex",
            account_identity
                .map(crate::providers::CacheIdentity::Resolved)
                .unwrap_or(crate::providers::CacheIdentity::Unresolved),
            "Codex",
            || {
                let scan = scan_local_usage(
                    &self.storage,
                    observed_at,
                    &pricing,
                    &mapped.quotas,
                    auth.account_id.as_deref(),
                    account_identity,
                    &live,
                );
                if scan.is_ok() {
                    *receipt = ReceiptEffect::Journaled;
                } else if auth.request_account_is_current() {
                    // A rolled-back scan did not commit its receipt either.
                    *receipt = ReceiptEffect::Missing(observed_at);
                }
                scan
            },
            &mut warnings,
        );
        Self::ensure_candidate_source_current(auth, account_identity)?;
        Ok(ProviderSnapshot {
            provider_id: "codex".into(),
            plan: mapped.plan,
            quotas: mapped.quotas,
            value_metrics: mapped.value_metrics,
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage,
            warnings,
            refreshed_at: observed_at,
        })
    }

    fn refresh_access_token(
        &self,
        auth: &mut CodexAuthState,
        receipt: &mut ReceiptEffect,
        now: chrono::DateTime<Utc>,
        warnings: &mut Vec<String>,
    ) -> Result<(), CodexError> {
        let refresh_token = auth
            .refresh_token
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or(CodexError::TokenExpired)?;
        let refreshed = self.client.refresh_token(refresh_token)?;
        if let Err(error) = auth.update_and_save_if_current(
            refreshed.access_token,
            refreshed.refresh_token,
            refreshed.id_token,
            now,
        ) {
            match error {
                auth::TokenSaveError::SameAccountConflict => {
                    *receipt = ReceiptEffect::Missing(now);
                    return Err(CodexError::AccountChanged);
                }
                auth::TokenSaveError::AccountChanged => return Err(CodexError::AccountChanged),
                auth::TokenSaveError::WriteFailed => {}
            }
            crate::app_error!(
                "auth:codex",
                "failed to persist rotated credentials; using them for this session only"
            );
            warnings.push(
                "The refreshed Codex login is active for this session but could not be saved."
                    .into(),
            );
        }
        Ok(())
    }
}

pub(crate) fn cycle_start(
    quotas: &[QuotaWindow],
    id: &str,
    now: chrono::DateTime<Utc>,
) -> Option<chrono::DateTime<Utc>> {
    let quota = quotas.iter().find(|quota| quota.id == id)?;
    let reset = quota.resets_at.filter(|reset| *reset > now)?;
    let seconds = i64::try_from(quota.period_seconds).ok()?;
    reset.checked_sub_signed(chrono::Duration::seconds(seconds))
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ResetCreditSubject(String);

impl ResetCreditSubject {
    fn from_auth(auth: &CodexAuthState) -> Option<Self> {
        auth.account_identity()
            .map(|identity| Self(account_identity_key(&identity)))
    }

    fn identity_key(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn synthetic(identity: &str) -> Self {
        Self(account_identity_key(identity))
    }
}

impl fmt::Debug for ResetCreditSubject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResetCreditSubject")
            .finish_non_exhaustive()
    }
}

fn account_identity_key(identity: &str) -> String {
    sha256_hex(identity.as_bytes())
}

fn validate_account_identity(
    expected: Option<&str>,
    observed: Option<&str>,
) -> Result<(), CodexError> {
    (expected == observed)
        .then_some(())
        .ok_or(CodexError::AccountChanged)
}

fn provider_error(error: CodexError) -> crate::providers::ProviderError {
    use crate::models::ProviderErrorKind as Kind;

    let kind = match error {
        CodexError::NotLoggedIn
        | CodexError::SessionExpired
        | CodexError::TokenConflict
        | CodexError::TokenRevoked
        | CodexError::TokenExpired
        | CodexError::InvalidAuth
        | CodexError::AccountChanged => Kind::Authentication,
        CodexError::ApiKeyOnly => Kind::Permission,
        CodexError::AuthWrite => Kind::CredentialStorage,
        CodexError::RequestFailed(429) => Kind::RateLimited,
        CodexError::RequestFailed(_) | CodexError::ConnectionFailed => Kind::Network,
        CodexError::InvalidResponse => Kind::InvalidResponse,
        CodexError::LocalUsage => Kind::LocalData,
        CodexError::Storage => Kind::Storage,
    };
    crate::providers::ProviderError::from_display(kind, error)
}

impl crate::providers::UsageProvider for CodexProvider {
    fn definition(&self) -> ProviderDefinition {
        definition()
    }

    fn has_local_credentials(&self) -> bool {
        CodexAuthState::has_local_credentials()
    }

    fn cache_identity(&self) -> crate::providers::CacheIdentity<'_> {
        self.account_identity
            .as_deref()
            .map(crate::providers::CacheIdentity::Resolved)
            .unwrap_or(crate::providers::CacheIdentity::Unresolved)
    }

    fn supports_account_names(&self) -> bool {
        true
    }

    fn account_identity(&self) -> Option<&str> {
        self.account_identity.as_deref()
    }

    fn refresh(&self) -> Result<ProviderSnapshot, crate::providers::ProviderError> {
        CodexProvider::refresh(self).map_err(provider_error)
    }

    fn refresh_for_service(
        &self,
    ) -> Result<crate::providers::ProviderRefresh, crate::providers::ProviderError> {
        let (snapshot, reset_credit_subject) = self
            .refresh_with_identity(Utc::now)
            .map_err(provider_error)?;
        let identity = reset_credit_subject
            .as_ref()
            .map(|subject| subject.0.clone());
        Ok(crate::providers::ProviderRefresh {
            snapshot,
            cache_identity: identity.clone(),
            account: identity.map(|identity| crate::providers::AccountRefresh {
                family: "codex",
                provider_id: "codex",
                identity,
            }),
            reset_credit_subject,
            paused_until: None,
        })
    }
}

#[cfg(test)]
mod account_tests {
    use std::sync::Arc;

    use tempfile::tempdir;

    use super::{validate_account_identity, CodexClient, CodexError, CodexProvider};
    use crate::{
        pricing::PricingStore,
        providers::{CacheIdentity, UsageProvider},
        storage::Storage,
    };

    #[test]
    fn pinned_account_rejects_a_different_or_unreadable_login() {
        assert!(validate_account_identity(Some("account-a"), Some("account-a")).is_ok());
        assert!(matches!(
            validate_account_identity(Some("account-a"), Some("account-b")),
            Err(CodexError::AccountChanged)
        ));
        assert!(matches!(
            validate_account_identity(Some("account-a"), None),
            Err(CodexError::AccountChanged)
        ));
        assert!(matches!(
            validate_account_identity(None, Some("account-b")),
            Err(CodexError::AccountChanged)
        ));
        assert!(validate_account_identity(None, None).is_ok());
    }

    #[test]
    fn cache_identity_tracks_the_launch_resolved_account() {
        let directory = tempdir().unwrap();
        let storage =
            Arc::new(Storage::open(&directory.path().join("tokenledger-omp.db")).unwrap());
        let pricing = Arc::new(PricingStore::new(directory.path().join("pricing")).unwrap());
        let provider = CodexProvider {
            account_identity: Some("account-a".into()),
            storage: storage.clone(),
            pricing: pricing.clone(),
            client: CodexClient::new().unwrap(),
        };
        let unresolved = CodexProvider {
            account_identity: None,
            storage,
            pricing,
            client: CodexClient::new().unwrap(),
        };

        assert_eq!(
            UsageProvider::cache_identity(&provider),
            CacheIdentity::Resolved("account-a")
        );
        assert_eq!(
            UsageProvider::cache_identity(&unresolved),
            CacheIdentity::Unresolved
        );
    }
}
