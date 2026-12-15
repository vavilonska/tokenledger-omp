mod auth;
mod client;
mod mapper;

use std::ffi::OsStr;

use chrono::Utc;
use reqwest::StatusCode;
use thiserror::Error;

use crate::models::{
    ApiKeyStatus, MetricDefinition, MetricSection, ProviderDefinition, ProviderErrorKind,
    ProviderLink, ProviderSnapshot, UsageHistory,
};

use self::{
    auth::ZaiAuthStore,
    client::{ZaiClient, ZaiResponse},
    mapper::{is_no_coding_plan, map_usage},
};

use super::{CacheIdentity, ProviderError, UsageProvider};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Region {
    Global,
    China,
}

impl Region {
    fn configured(value: Option<&OsStr>) -> Result<Self, ZaiError> {
        let Some(value) = value else {
            return Ok(Self::Global);
        };
        let value = value.to_str().ok_or(ZaiError::InvalidRegion)?.trim();
        if value.eq_ignore_ascii_case("global") {
            Ok(Self::Global)
        } else if value.eq_ignore_ascii_case("cn") {
            Ok(Self::China)
        } else {
            Err(ZaiError::InvalidRegion)
        }
    }
}

#[cfg(test)]
pub(crate) fn definition() -> ProviderDefinition {
    regional_definition(Some(Region::Global))
}

fn regional_definition(region: Option<Region>) -> ProviderDefinition {
    let (display_name, links) = match region {
        Some(Region::Global) => (
            "Z.ai",
            vec![
                ProviderLink::new(
                    "Dashboard",
                    "https://z.ai/manage-apikey/coding-plan/personal/my-plan",
                ),
                ProviderLink::new("API Keys", "https://z.ai/manage-apikey/apikey-list"),
            ],
        ),
        Some(Region::China) => (
            "Z.ai (BigModel China)",
            vec![
                ProviderLink::new(
                    "Dashboard",
                    "https://www.bigmodel.cn/coding-plan/personal/usage",
                ),
                ProviderLink::new("API Keys", "https://bigmodel.cn/apikey/coding-plan-per"),
            ],
        ),
        None => ("Z.ai (invalid region)", Vec::new()),
    };
    ProviderDefinition {
        id: "zai".into(),
        display_name: display_name.into(),
        short_name: "Z".into(),
        fallback_enabled: false,
        local_usage_source_note: None,
        links,
        metrics: vec![
            MetricDefinition::quota(
                "zai.session",
                "Session",
                "session",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "S",
            ),
            MetricDefinition::quota(
                "zai.weekly",
                "Weekly",
                "weekly",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "W",
            ),
            MetricDefinition::quota(
                "zai.webSearches",
                "Web Searches",
                "webSearches",
                false,
                true,
                MetricSection::OnDemand,
                false,
                "Search",
            ),
        ],
    }
}

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub(super) enum ZaiError {
    #[error("Set OPENQUOTA_ZAI_REGION to global or cn and restart TokenLedger OMP.")]
    InvalidRegion,
    #[error("Add a Z.ai API key for the selected region in Customize.")]
    MissingKey,
    #[error(
        "The GLM Coding Plan API key is invalid in this region. Check the key and selected region."
    )]
    InvalidKey,
    #[error("Could not reach Z.ai. Check your internet connection.")]
    ConnectionFailed,
    #[error("Z.ai usage data is temporarily unavailable.")]
    InvalidResponse,
    #[error("Z.ai request failed (HTTP {0}).")]
    RequestFailed(u16),
    #[error("No active GLM Coding Plan in the selected region.")]
    NoCodingPlan,
    #[error("The Z.ai API key could not be read or updated.")]
    CredentialStorage,
}

impl From<ZaiError> for ProviderError {
    fn from(error: ZaiError) -> Self {
        let kind = match error {
            ZaiError::InvalidRegion => ProviderErrorKind::LocalData,
            ZaiError::MissingKey | ZaiError::InvalidKey => ProviderErrorKind::Authentication,
            ZaiError::ConnectionFailed => ProviderErrorKind::Network,
            ZaiError::RequestFailed(429) => ProviderErrorKind::RateLimited,
            ZaiError::RequestFailed(401 | 403) => ProviderErrorKind::Authentication,
            ZaiError::NoCodingPlan => ProviderErrorKind::Permission,
            ZaiError::RequestFailed(_) | ZaiError::InvalidResponse => {
                ProviderErrorKind::InvalidResponse
            }
            ZaiError::CredentialStorage => ProviderErrorKind::CredentialStorage,
        };
        ProviderError::new(kind, error.to_string())
    }
}

pub struct ZaiProvider {
    config: Result<ZaiConfig, ZaiError>,
}

struct ZaiConfig {
    region: Region,
    auth: ZaiAuthStore,
    client: Result<ZaiClient, ZaiError>,
}

impl Default for ZaiProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl ZaiProvider {
    pub fn new() -> Self {
        Self::configured(std::env::var_os("OPENQUOTA_ZAI_REGION").as_deref())
    }

    fn configured(value: Option<&OsStr>) -> Self {
        // Freeze the credential namespace and both destinations together for this launch.
        Self {
            config: Region::configured(value).map(|region| ZaiConfig {
                region,
                auth: ZaiAuthStore::new(region),
                client: ZaiClient::new(region),
            }),
        }
    }

    fn config(&self) -> Result<&ZaiConfig, ZaiError> {
        self.config.as_ref().map_err(|error| *error)
    }

    #[cfg(test)]
    fn with_dependencies(auth: ZaiAuthStore, client: ZaiClient) -> Self {
        Self {
            config: Ok(ZaiConfig {
                region: client.region,
                auth,
                client: Ok(client),
            }),
        }
    }
}

impl ZaiConfig {
    fn refresh_snapshot(&self) -> Result<ProviderSnapshot, ProviderError> {
        let client = self.client.as_ref().map_err(|error| *error)?;
        let api_key = self.auth.load()?.ok_or(ZaiError::MissingKey)?;
        let quota = required_response(client.fetch_quota(api_key.as_str()))?;
        if is_no_coding_plan(&quota.body) {
            return Err(ZaiError::NoCodingPlan.into());
        }
        let subscription = client
            .fetch_subscription(api_key.as_str())
            .ok()
            .filter(|response| response.status.is_success());
        let mapped = map_usage(
            &quota.body,
            subscription.as_ref().map(|response| &response.body),
        )?;
        Ok(ProviderSnapshot {
            provider_id: "zai".into(),
            plan: mapped.plan,
            quotas: mapped.quotas,
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage: UsageHistory::default(),
            warnings: Vec::new(),
            refreshed_at: Utc::now(),
        })
    }
}

impl UsageProvider for ZaiProvider {
    fn definition(&self) -> ProviderDefinition {
        regional_definition(self.config().ok().map(|config| config.region))
    }

    fn cache_identity(&self) -> CacheIdentity<'_> {
        match self.config() {
            Ok(config) => match config.region {
                Region::Global => CacheIdentity::Resolved("zai:global"),
                Region::China => CacheIdentity::Resolved("zai:cn"),
            },
            Err(_) => CacheIdentity::Unavailable,
        }
    }

    fn has_local_credentials(&self) -> bool {
        self.config()
            .is_ok_and(|config| config.auth.has_local_credentials())
    }

    fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
        self.config()?.refresh_snapshot()
    }

    fn api_key_status(&self) -> Option<Result<ApiKeyStatus, ProviderError>> {
        Some(
            self.config()
                .and_then(|config| config.auth.status())
                .map_err(ProviderError::from),
        )
    }

    fn supports_api_key_configuration(&self) -> bool {
        true
    }

    fn save_api_key(&self, value: &str) -> Result<(), ProviderError> {
        self.config()?.auth.save(value).map_err(ProviderError::from)
    }

    fn delete_api_key(&self) -> Result<(), ProviderError> {
        self.config()?.auth.delete().map_err(ProviderError::from)
    }
}

fn required_response(response: Result<ZaiResponse, ZaiError>) -> Result<ZaiResponse, ZaiError> {
    let response = response?;
    if matches!(
        response.status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return Err(ZaiError::InvalidKey);
    }
    if !response.status.is_success() {
        return Err(ZaiError::RequestFailed(response.status.as_u16()));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use crate::{
        models::{ApiKeyStatus, MetricSection, ProviderErrorKind, QuotaFormat},
        providers::{
            api_key::{ApiKeyStore, EnvironmentReader, SecretBackend, SecretBytes},
            test_http, CacheIdentity, UsageProvider,
        },
        storage::Storage,
    };

    use super::{auth::ZaiAuthStore, client::ZaiClient, definition, Region, ZaiError, ZaiProvider};

    #[derive(Default)]
    struct MemorySecrets(Mutex<HashMap<String, Vec<u8>>>);

    impl SecretBackend for MemorySecrets {
        fn read(&self, account: &str) -> Result<Option<SecretBytes>, String> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(account)
                .cloned()
                .map(SecretBytes::new))
        }

        fn write(&self, account: &str, value: &[u8]) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .insert(account.to_owned(), value.to_vec());
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(account);
            Ok(())
        }
    }

    struct Environment(HashMap<String, String>);

    impl EnvironmentReader for Environment {
        fn value(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
    }

    fn auth(key: Option<&str>) -> ZaiAuthStore {
        test_auth(Region::Global, key)
    }

    fn test_auth(region: Region, key: Option<&str>) -> ZaiAuthStore {
        let (account, names, _) = region.key_sources();
        ZaiAuthStore::with_store(ApiKeyStore::with_backends(
            account,
            names[0],
            Arc::new(MemorySecrets::default()),
            Arc::new(Environment(
                key.map(|value| HashMap::from([(names[0].into(), value.into())]))
                    .unwrap_or_default(),
            )),
        ))
    }

    fn provider(
        key: Option<&str>,
        quota_status: u16,
        quota_body: &str,
        subscription_status: u16,
        subscription_body: &str,
    ) -> ZaiProvider {
        let quota_url = test_http::serve_once(quota_status, &[], quota_body);
        let subscription_url = test_http::serve_once(subscription_status, &[], subscription_body);
        ZaiProvider::with_dependencies(
            auth(key),
            ZaiClient::for_test(
                Region::Global,
                &subscription_url,
                &quota_url,
                Duration::from_secs(1),
            ),
        )
    }

    #[test]
    fn invalid_region_disables_only_zai_without_credentials_links_or_cache() {
        for value in ["", "china", "https://api.z.ai", "cn/secret-value"] {
            let provider = ZaiProvider::configured(Some(value.as_ref()));
            assert_eq!(provider.cache_identity(), CacheIdentity::Unavailable);
            assert!(provider.definition().links.is_empty());
            assert!(!provider.has_local_credentials());
            for error in [
                provider.refresh().unwrap_err(),
                provider.api_key_status().unwrap().unwrap_err(),
                provider.save_api_key("secret-value").unwrap_err(),
                provider.delete_api_key().unwrap_err(),
            ] {
                assert_eq!(error.kind(), ProviderErrorKind::LocalData);
                assert!(!error.to_string().contains("secret-value"));
            }
        }
    }

    #[test]
    fn client_construction_failure_is_a_provider_error_before_key_lookup() {
        let mut provider =
            ZaiProvider::with_dependencies(auth(None), ZaiClient::new(Region::Global).unwrap());
        provider.config.as_mut().unwrap().client = Err(ZaiError::ConnectionFailed);
        assert_eq!(
            provider.refresh().unwrap_err().kind(),
            ProviderErrorKind::Network
        );
        assert_eq!(
            provider.api_key_status().unwrap().unwrap(),
            ApiKeyStatus::NotSet
        );
    }

    #[test]
    fn china_uses_bigmodel_links_and_never_reuses_global_or_legacy_snapshots() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&directory.path().join("zai.db")).unwrap();
        let global = provider(
            Some("global-key"),
            200,
            include_str!("fixtures/quota.json"),
            200,
            "{}",
        );
        let cn = ZaiProvider::with_dependencies(
            test_auth(Region::China, Some("cn-key")),
            ZaiClient::for_test(
                Region::China,
                &test_http::serve_once(200, &[], include_str!("fixtures/subscription.json")),
                &test_http::serve_once(
                    200,
                    &[],
                    r#"{"data":{"limits":[
                    {"type":"CREDIT_LIMIT","unit":3,"number":5,"percentage":0},
                    {"name":"CREDIT_LIMIT","unit":6,"number":1,"percentage":39}
                ]}}"#,
                ),
                Duration::from_secs(1),
            ),
        );
        let definition = cn.definition();
        assert!(definition.display_name.contains("BigModel"));
        assert_eq!(
            definition.links[0].url,
            "https://www.bigmodel.cn/coding-plan/personal/usage"
        );
        assert_eq!(
            definition.links[1].url,
            "https://bigmodel.cn/apikey/coding-plan-per"
        );
        let global_refresh = global.refresh_for_service().unwrap();
        let cn_refresh = cn.refresh_for_service().unwrap();
        assert_eq!(cn_refresh.snapshot.plan.as_deref(), Some("GLM Coding Pro"));
        assert_eq!(cn_refresh.snapshot.quotas[0].id, "session");
        assert_eq!(cn_refresh.snapshot.quotas[0].used_percent, 0.0);
        assert_eq!(cn_refresh.snapshot.quotas[1].id, "weekly");
        assert_eq!(cn_refresh.snapshot.quotas[1].used_percent, 39.0);
        let load = |provider: &ZaiProvider| {
            storage
                .load_snapshot_for_identity("zai", provider.cache_identity())
                .unwrap()
        };
        storage.save_snapshot(&global_refresh.snapshot).unwrap();
        assert!(load(&cn).is_none());
        assert!(load(&global).is_none());
        for (refresh, same, other) in [(&global_refresh, &global, &cn), (&cn_refresh, &cn, &global)]
        {
            storage
                .save_snapshot_for_identity(&refresh.snapshot, refresh.cache_identity.as_deref())
                .unwrap();
            assert_eq!(load(same).as_ref(), Some(&refresh.snapshot));
            assert!(load(other).is_none());
            assert!(load(&ZaiProvider::configured(Some("unknown".as_ref()))).is_none());
        }
    }

    #[test]
    fn refresh_maps_required_quota_and_optional_subscription() {
        let snapshot = provider(
            Some("secret"),
            200,
            include_str!("fixtures/quota.json"),
            200,
            include_str!("fixtures/subscription.json"),
        )
        .refresh()
        .unwrap();

        assert_eq!(snapshot.plan.as_deref(), Some("GLM Coding Pro"));
        assert_eq!(
            snapshot
                .quotas
                .iter()
                .map(|quota| quota.id.as_str())
                .collect::<Vec<_>>(),
            ["session", "weekly", "webSearches"]
        );
        assert_eq!(snapshot.quotas[2].format, QuotaFormat::Count);
        assert_eq!(snapshot.quotas[2].unit.as_deref(), Some("searches"));
        assert!(snapshot.status_metrics.is_empty());
        assert!(snapshot.warnings.is_empty());
    }

    #[test]
    fn subscription_failure_does_not_blank_required_quota() {
        let snapshot = provider(
            Some("secret"),
            200,
            include_str!("fixtures/quota.json"),
            503,
            "{}",
        )
        .refresh()
        .unwrap();

        assert_eq!(snapshot.plan, None);
        assert_eq!(snapshot.quotas.len(), 3);
    }

    #[test]
    fn missing_invalid_and_rate_limited_keys_are_distinct() {
        let missing = provider(None, 200, "{}", 200, "{}").refresh().unwrap_err();
        assert_eq!(missing.kind(), ProviderErrorKind::Authentication);
        assert!(missing.to_string().contains("Add a Z.ai API key"));

        for status in [401, 403] {
            let invalid = provider(Some("bad-key"), status, "{}", 200, "{}")
                .refresh()
                .unwrap_err();
            assert_eq!(invalid.kind(), ProviderErrorKind::Authentication);
            assert!(invalid.to_string().contains("invalid"));
            assert!(!invalid.to_string().contains("bad-key"));
        }

        let rate_limited = provider(Some("secret"), 429, "{}", 200, "{}")
            .refresh()
            .unwrap_err();
        assert_eq!(rate_limited.kind(), ProviderErrorKind::RateLimited);
    }

    #[test]
    fn no_coding_plan_and_malformed_payloads_are_typed() {
        let no_plan = provider(
            Some("secret"),
            200,
            r#"{"code":500,"msg":"Current user has no coding plan","success":false}"#,
            200,
            include_str!("fixtures/subscription.json"),
        )
        .refresh()
        .unwrap_err();
        assert_eq!(no_plan.kind(), ProviderErrorKind::Permission);
        assert!(no_plan.to_string().contains("GLM Coding Plan"));

        let malformed = provider(
            Some("secret"),
            200,
            r#"{"data":{"limits":[{"type":"TOKENS_LIMIT","unit":3,"number":5}]}}"#,
            200,
            include_str!("fixtures/subscription.json"),
        )
        .refresh()
        .unwrap_err();
        assert_eq!(malformed.kind(), ProviderErrorKind::InvalidResponse);
    }

    #[test]
    fn transport_and_timeout_errors_do_not_expose_the_key() {
        let subscription_url = test_http::serve_once(200, &[], "{}");
        let provider = ZaiProvider::with_dependencies(
            auth(Some("super-secret-key")),
            ZaiClient::for_test(
                Region::Global,
                &subscription_url,
                "http://127.0.0.1:1",
                Duration::from_millis(100),
            ),
        );
        let error = provider.refresh().unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Network);
        assert!(!error.to_string().contains("super-secret-key"));

        let delayed = test_http::serve_once_after(
            test_http::TIMEOUT_TEST_RESPONSE_DELAY,
            200,
            &[],
            include_str!("fixtures/quota.json"),
        );
        let subscription_url = test_http::serve_once(200, &[], "{}");
        let timeout = ZaiProvider::with_dependencies(
            auth(Some("another-secret")),
            ZaiClient::for_test(
                Region::Global,
                &subscription_url,
                &delayed,
                test_http::TIMEOUT_TEST_CLIENT_LIMIT,
            ),
        )
        .refresh()
        .unwrap_err();
        assert_eq!(timeout.kind(), ProviderErrorKind::Network);
        assert!(!timeout.to_string().contains("another-secret"));
    }

    #[test]
    fn api_key_capability_uses_the_secure_vault_and_falls_back_to_environment() {
        let provider = provider(
            Some("environment-key"),
            200,
            include_str!("fixtures/quota.json"),
            200,
            include_str!("fixtures/subscription.json"),
        );
        assert_eq!(
            provider.api_key_status().unwrap().unwrap(),
            ApiKeyStatus::FromEnvironment
        );

        provider.save_api_key("saved-key").unwrap();
        assert_eq!(
            provider.api_key_status().unwrap().unwrap(),
            ApiKeyStatus::OverrideActive
        );

        provider.delete_api_key().unwrap();
        assert_eq!(
            provider.api_key_status().unwrap().unwrap(),
            ApiKeyStatus::FromEnvironment
        );
    }

    #[test]
    fn definition_exposes_expected_links_and_default_metric_layout() {
        let definition = definition();
        assert_eq!(definition.id, "zai");
        assert_eq!(definition.display_name, "Z.ai");
        assert_eq!(
            definition
                .links
                .iter()
                .map(|link| link.label.as_str())
                .collect::<Vec<_>>(),
            ["Dashboard", "API Keys"]
        );

        let metric = |id: &str| {
            definition
                .metrics
                .iter()
                .find(|metric| metric.id == id)
                .unwrap()
        };
        assert_eq!(
            metric("zai.session").default_section,
            MetricSection::AlwaysVisible
        );
        assert!(metric("zai.session").default_pinned);
        assert!(!metric("zai.session").source.session_window());
        assert_eq!(
            metric("zai.weekly").default_section,
            MetricSection::AlwaysVisible
        );
        assert!(metric("zai.weekly").default_pinned);
        assert_eq!(
            metric("zai.webSearches").default_section,
            MetricSection::OnDemand
        );
        assert!(!metric("zai.webSearches").default_pinned);
    }
}
