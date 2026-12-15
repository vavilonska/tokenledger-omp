use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::{
    hashing::{hex_digest, sha256_hex},
    providers::credential_store::{read_generic_password, write_generic_password},
};

use super::ClaudeError;

const DEFAULT_API_BASE: &str = "https://api.anthropic.com";
const DEFAULT_REFRESH_BASE: &str = "https://platform.claude.com";
const DEFAULT_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const NON_PROD_CLIENT_ID: &str = "22422756-60c9-4084-8eb7-27705fd5cf9a";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClaudeOAuth {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub expires_at: Option<f64>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub scopes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeCredentialsFile {
    claude_ai_oauth: Option<ClaudeOAuth>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CredentialSource {
    File(PathBuf),
    Keychain { service: String, account: String },
    Environment,
}

#[derive(Debug, Clone)]
pub struct ClaudeCredential {
    pub oauth: ClaudeOAuth,
    source: CredentialSource,
    document: ClaudeCredentialsFile,
    pub inference_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeCredentialGeneration {
    entries: Vec<ClaudeCredentialGenerationEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub(super) enum ClaudeCredentialScope {
    Standard,
    ConfigDir {
        path: PathBuf,
        keychain_literal: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaudeCredentialGenerationEntry {
    source: CredentialSource,
    oauth_fingerprint: [u8; 32],
}

impl ClaudeCredentialGeneration {
    pub fn from_candidates(candidates: &[ClaudeCredential]) -> Self {
        Self {
            entries: candidates
                .iter()
                .filter(|candidate| !candidate.inference_only)
                .map(|candidate| ClaudeCredentialGenerationEntry {
                    source: candidate.source.clone(),
                    oauth_fingerprint: oauth_generation_fingerprint(&candidate.oauth),
                })
                .collect(),
        }
    }

    pub(super) fn cache_key(
        &self,
        credential: &ClaudeCredential,
        provider_id: &str,
        identity: &str,
    ) -> String {
        let mut digest = Sha256::new();
        update_text(&mut digest, provider_id);
        update_text(&mut digest, identity);
        digest.update((self.entries.len() as u64).to_le_bytes());
        for entry in &self.entries {
            // Mark the active position even if two stores contain the same token pair.
            digest.update([u8::from(entry.source == credential.source)]);
            match &entry.source {
                CredentialSource::File(path) => {
                    digest.update([0]);
                    let bytes = path.as_os_str().as_encoded_bytes();
                    digest.update((bytes.len() as u64).to_le_bytes());
                    digest.update(bytes);
                }
                CredentialSource::Keychain { service, account } => {
                    digest.update([1]);
                    update_text(&mut digest, service);
                    update_text(&mut digest, account);
                }
                CredentialSource::Environment => digest.update([2]),
            }
            digest.update(entry.oauth_fingerprint);
        }
        digest.update(credential.fingerprint());
        hex_digest(&digest.finalize())
    }

    pub fn replacing(&self, credential: &ClaudeCredential) -> Option<Self> {
        let mut updated = self.clone();
        let entry = updated
            .entries
            .iter_mut()
            .find(|entry| entry.source == credential.source)?;
        entry.oauth_fingerprint = oauth_generation_fingerprint(&credential.oauth);
        Some(updated)
    }
}

impl ClaudeCredential {
    pub fn access_token(&self) -> Option<&str> {
        self.oauth
            .access_token
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    pub fn has_profile_scope(&self) -> bool {
        if self.inference_only {
            return false;
        }
        self.oauth.scopes.as_ref().is_none_or(|scopes| {
            scopes.is_empty() || scopes.iter().any(|scope| scope == "user:profile")
        })
    }

    pub fn needs_refresh(&self, now_millis: i64) -> bool {
        self.oauth
            .expires_at
            .is_some_and(|expires| expires - now_millis as f64 <= 5.0 * 60.0 * 1000.0)
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        let access = Sha256::digest(
            self.oauth
                .access_token
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        let refresh = Sha256::digest(
            self.oauth
                .refresh_token
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        let mut pair = Sha256::new();
        pair.update(access);
        pair.update(refresh);
        pair.finalize().into()
    }

    pub(super) fn update_and_save(
        &mut self,
        access_token: String,
        refresh_token: Option<String>,
        expires_in: Option<f64>,
        now_millis: i64,
        expected_generation: &ClaudeCredentialGeneration,
        scope: &ClaudeCredentialScope,
    ) -> Result<bool, ClaudeError> {
        self.update_and_save_with_generation(
            access_token,
            refresh_token,
            expires_in,
            now_millis,
            expected_generation,
            || credential_generation(scope),
        )
    }

    fn update_and_save_with_generation<F>(
        &mut self,
        access_token: String,
        refresh_token: Option<String>,
        expires_in: Option<f64>,
        now_millis: i64,
        expected_generation: &ClaudeCredentialGeneration,
        current_generation: F,
    ) -> Result<bool, ClaudeError>
    where
        F: FnOnce() -> ClaudeCredentialGeneration,
    {
        if current_generation() != *expected_generation {
            return Err(ClaudeError::CredentialsChanged);
        }
        self.oauth.access_token = Some(access_token);
        if let Some(refresh_token) = refresh_token.filter(|value| !value.is_empty()) {
            self.oauth.refresh_token = Some(refresh_token);
        }
        if let Some(expires_in) = expires_in {
            self.oauth.expires_at = Some(now_millis as f64 + expires_in * 1000.0);
        }
        self.document.claude_ai_oauth = Some(self.oauth.clone());
        let bytes = serde_json::to_vec(&self.document).map_err(|_| ClaudeError::AuthWrite)?;
        match &self.source {
            CredentialSource::File(path) => {
                write_private_file_atomic(path, &bytes)?;
                Ok(true)
            }
            CredentialSource::Keychain { service, account } => {
                write_generic_password(service, account, &bytes)
                    .map_err(|_| ClaudeError::AuthWrite)?;
                Ok(true)
            }
            CredentialSource::Environment => Ok(false),
        }
    }
}

pub(super) fn credential_generation(scope: &ClaudeCredentialScope) -> ClaudeCredentialGeneration {
    ClaudeCredentialGeneration::from_candidates(&load_candidates(scope))
}

fn oauth_generation_fingerprint(oauth: &ClaudeOAuth) -> [u8; 32] {
    let mut fingerprint = Sha256::new();
    update_optional_text(&mut fingerprint, oauth.access_token.as_deref());
    update_optional_text(&mut fingerprint, oauth.refresh_token.as_deref());
    match oauth.expires_at {
        Some(value) => {
            fingerprint.update([1]);
            fingerprint.update(value.to_bits().to_le_bytes());
        }
        None => fingerprint.update([0]),
    }
    update_optional_text(&mut fingerprint, oauth.subscription_type.as_deref());
    update_optional_text(&mut fingerprint, oauth.rate_limit_tier.as_deref());
    match oauth.scopes.as_ref() {
        Some(scopes) => {
            fingerprint.update([1]);
            fingerprint.update((scopes.len() as u64).to_le_bytes());
            for scope in scopes {
                update_text(&mut fingerprint, scope);
            }
        }
        None => fingerprint.update([0]),
    }
    fingerprint.finalize().into()
}

fn update_optional_text(fingerprint: &mut Sha256, value: Option<&str>) {
    match value {
        Some(value) => {
            fingerprint.update([1]);
            update_text(fingerprint, value);
        }
        None => fingerprint.update([0]),
    }
}

fn update_text(fingerprint: &mut Sha256, value: &str) {
    fingerprint.update((value.len() as u64).to_le_bytes());
    fingerprint.update(value.as_bytes());
}

fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), ClaudeError> {
    let parent = path.parent().ok_or(ClaudeError::AuthWrite)?;
    fs::create_dir_all(parent).map_err(|_| ClaudeError::AuthWrite)?;
    let mut temporary = NamedTempFile::new_in(parent).map_err(|_| ClaudeError::AuthWrite)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| ClaudeError::AuthWrite)?;
    }
    temporary
        .write_all(bytes)
        .map_err(|_| ClaudeError::AuthWrite)?;
    temporary.flush().map_err(|_| ClaudeError::AuthWrite)?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|_| ClaudeError::AuthWrite)?;
    temporary
        .persist(path)
        .map_err(|_| ClaudeError::AuthWrite)?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ClaudeOAuthConfig {
    pub usage_url: String,
    pub refresh_url: String,
    pub client_id: String,
}

pub(super) fn has_local_credentials(scope: &ClaudeCredentialScope) -> bool {
    !load_candidates(scope).is_empty()
}

pub fn has_desktop_app_data() -> bool {
    #[cfg(target_os = "macos")]
    {
        has_desktop_app_material_at(&home_directory())
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(any(target_os = "macos", test))]
fn has_desktop_app_material_at(home: &Path) -> bool {
    let root = home
        .join("Library")
        .join("Application Support")
        .join("Claude");
    let Ok(document) = fs::read(root.join("config.json")) else {
        return false;
    };
    let Ok(config) = serde_json::from_slice::<serde_json::Value>(&document) else {
        return false;
    };
    let has_token_cache = ["oauth:tokenCacheV2", "oauth:tokenCache"]
        .into_iter()
        .any(|key| {
            config
                .get(key)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        });
    has_token_cache
        && [root.join("Cookies"), root.join("Network").join("Cookies")]
            .into_iter()
            .any(|path| path.is_file())
}

pub(super) fn load_candidates(scope: &ClaudeCredentialScope) -> Vec<ClaudeCredential> {
    load_candidates_with_environment(scope, env_text("CLAUDE_CODE_OAUTH_TOKEN"))
}

fn load_candidates_with_environment(
    scope: &ClaudeCredentialScope,
    environment_token: Option<String>,
) -> Vec<ClaudeCredential> {
    let file = {
        let path = credential_path(scope);
        fs::read(&path)
            .ok()
            .and_then(|bytes| parse_candidate(&bytes, CredentialSource::File(path), false))
    };
    let load_keychain = || {
        let mut candidate = None;
        for (service, account) in keychain_candidates(scope) {
            let Ok(Some(bytes)) = read_generic_password(&service, &account) else {
                continue;
            };
            if let Some(credential) = parse_candidate(
                &bytes,
                CredentialSource::Keychain { service, account },
                false,
            ) {
                candidate = Some(credential);
                break;
            }
        }
        candidate
    };

    let mut stored = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(credential) = load_keychain() {
        stored.push(credential);
    }
    #[cfg(not(target_os = "macos"))]
    let needs_keychain_fallback = file.is_none();
    if let Some(credential) = file {
        stored.push(credential);
    }
    #[cfg(not(target_os = "macos"))]
    if needs_keychain_fallback {
        if let Some(credential) = load_keychain() {
            stored.push(credential);
        }
    }

    if !matches!(scope, ClaudeCredentialScope::Standard) {
        return stored;
    }
    let Some(environment_token) = environment_token else {
        return stored;
    };
    let base = stored.first().cloned().unwrap_or(ClaudeCredential {
        oauth: ClaudeOAuth::default(),
        source: CredentialSource::Environment,
        document: ClaudeCredentialsFile::default(),
        inference_only: true,
    });
    let mut oauth = base.oauth;
    oauth.access_token = Some(environment_token);
    let environment = ClaudeCredential {
        oauth,
        source: CredentialSource::Environment,
        document: base.document,
        inference_only: true,
    };
    let live = stored
        .into_iter()
        .filter(|candidate| candidate.has_profile_scope())
        .collect::<Vec<_>>();
    if live.is_empty() {
        vec![environment]
    } else {
        live.into_iter().chain(Some(environment)).collect()
    }
}

pub fn oauth_config() -> Result<ClaudeOAuthConfig, ClaudeError> {
    let (base, refresh_base, default_client_id, _) = resolved_oauth_settings();
    ClaudeOAuthConfig::from_bases(
        &base,
        refresh_base,
        env_text("CLAUDE_CODE_OAUTH_CLIENT_ID").unwrap_or_else(|| default_client_id.into()),
    )
}

impl ClaudeOAuthConfig {
    pub(super) fn from_bases(
        base: &str,
        refresh_base: Option<&str>,
        client_id: String,
    ) -> Result<Self, ClaudeError> {
        let mut usage = parse_oauth_url(base.trim_end_matches('/'))?;
        let mut refresh = match refresh_base {
            Some(base) => parse_oauth_url(base.trim_end_matches('/'))?,
            None => usage.clone(),
        };
        usage
            .path_segments_mut()
            .map_err(|_| ClaudeError::InvalidOAuthUrl)?
            .pop_if_empty()
            .extend(["api", "oauth", "usage"]);
        refresh
            .path_segments_mut()
            .map_err(|_| ClaudeError::InvalidOAuthUrl)?
            .pop_if_empty()
            .extend(["v1", "oauth", "token"]);
        Ok(Self {
            usage_url: usage.into(),
            refresh_url: refresh.into(),
            client_id,
        })
    }
}

fn resolved_oauth_settings() -> (String, Option<&'static str>, &'static str, &'static str) {
    let mut base = DEFAULT_API_BASE.to_owned();
    let mut refresh = Some(DEFAULT_REFRESH_BASE);
    let mut client_id = DEFAULT_CLIENT_ID;
    let mut suffix = "";
    if env_text("USER_TYPE").as_deref() == Some("ant") && env_flag("USE_LOCAL_OAUTH") {
        base = env_text("CLAUDE_LOCAL_OAUTH_API_BASE")
            .unwrap_or_else(|| "http://localhost:8000".into());
        refresh = None;
        client_id = NON_PROD_CLIENT_ID;
        suffix = "-local-oauth";
    } else if env_text("USER_TYPE").as_deref() == Some("ant") && env_flag("USE_STAGING_OAUTH") {
        base = "https://api-staging.anthropic.com".into();
        refresh = Some("https://platform.staging.ant.dev");
        client_id = NON_PROD_CLIENT_ID;
        suffix = "-staging-oauth";
    }
    if let Some(custom) = env_text("CLAUDE_CODE_CUSTOM_OAUTH_URL") {
        base = custom;
        refresh = None;
        suffix = "-custom-oauth";
    }
    (base, refresh, client_id, suffix)
}

pub(crate) fn parse_oauth_url(value: &str) -> Result<reqwest::Url, ClaudeError> {
    // The URL parser normalizes empty userinfo and can repair missing authority delimiters.
    let (scheme, rest) = value
        .split_once("://")
        .ok_or(ClaudeError::InvalidOAuthUrl)?;
    let authority = rest.split('/').next().unwrap_or_default();
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || authority.is_empty()
        || authority.contains('@')
        || value.contains('\\')
        || value.chars().any(char::is_control)
    {
        return Err(ClaudeError::InvalidOAuthUrl);
    }
    let url = reqwest::Url::parse(value).map_err(|_| ClaudeError::InvalidOAuthUrl)?;
    if !oauth_url_is_secure(&url) {
        return Err(ClaudeError::InvalidOAuthUrl);
    }
    Ok(url)
}

pub(super) fn oauth_url_is_secure(url: &reqwest::Url) -> bool {
    url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && (url.scheme() == "https" || (url.scheme() == "http" && oauth_loopback(url)))
}

pub(super) fn oauth_loopback(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        matches!(host, "localhost" | "localhost." | "[::1]")
            || host
                .parse::<std::net::Ipv4Addr>()
                .is_ok_and(|address| address.is_loopback())
    })
}

fn parse_candidate(
    bytes: &[u8],
    source: CredentialSource,
    inference_only: bool,
) -> Option<ClaudeCredential> {
    let document = parse_credentials(bytes)?;
    let oauth = document.claude_ai_oauth.clone()?;
    oauth
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    Some(ClaudeCredential {
        oauth,
        source,
        document,
        inference_only,
    })
}

fn parse_credentials(bytes: &[u8]) -> Option<ClaudeCredentialsFile> {
    serde_json::from_slice(bytes).ok().or_else(|| {
        let text = std::str::from_utf8(bytes).ok()?.trim();
        if !text.len().is_multiple_of(2) || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let decoded = (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).ok())
            .collect::<Option<Vec<_>>>()?;
        serde_json::from_slice(&decoded).ok()
    })
}

pub(super) fn credentials_have_access_token(bytes: &[u8]) -> bool {
    parse_credentials(bytes)
        .and_then(|document| document.claude_ai_oauth)
        .and_then(|oauth| oauth.access_token)
        .is_some_and(|token| !token.trim().is_empty())
}

fn credential_path(scope: &ClaudeCredentialScope) -> PathBuf {
    match scope {
        ClaudeCredentialScope::Standard => claude_home(),
        ClaudeCredentialScope::ConfigDir { path, .. } => path.clone(),
    }
    .join(".credentials.json")
}

pub fn claude_home() -> PathBuf {
    env_text("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_directory().join(".claude"))
}

fn keychain_candidates(scope: &ClaudeCredentialScope) -> Vec<(String, String)> {
    let suffix = resolved_oauth_settings().3;
    let service = format!("Claude Code{suffix}-credentials");
    let services = match scope {
        ClaudeCredentialScope::Standard => {
            if let Some(config_dir) = env_text("CLAUDE_CONFIG_DIR") {
                vec![scoped_keychain_service_name(&config_dir), service]
            } else {
                vec![service]
            }
        }
        ClaudeCredentialScope::ConfigDir {
            keychain_literal, ..
        } => vec![scoped_keychain_service_name(keychain_literal)],
    };
    let accounts = keychain_accounts();
    services
        .into_iter()
        .flat_map(|service| {
            accounts
                .iter()
                .cloned()
                .map(move |account| (service.clone(), account))
        })
        .collect()
}

pub(super) fn scoped_keychain_service_name(config_dir_literal: &str) -> String {
    let suffix = resolved_oauth_settings().3;
    let service = format!("Claude Code{suffix}-credentials");
    let normalized = config_dir_literal.replace('\\', "/");
    let hash = sha256_hex(normalized.as_bytes());
    format!("{service}-{}", &hash[..8])
}

pub(super) fn keychain_accounts() -> Vec<String> {
    let user = env_text("USER")
        .or_else(|| env_text("USERNAME"))
        .unwrap_or_default();
    let mut accounts = vec![user, String::new()];
    accounts.dedup();
    accounts
}

fn env_text(name: &str) -> Option<String> {
    crate::provider_environment::value(name)
}

fn env_flag(name: &str) -> bool {
    env_text(name)
        .map(|value| {
            !matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(false)
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use chrono::Utc;
    use tempfile::tempdir;

    use super::{
        has_desktop_app_material_at, load_candidates_with_environment, parse_credentials,
        write_private_file_atomic, ClaudeCredential, ClaudeCredentialGeneration,
        ClaudeCredentialScope, ClaudeCredentialsFile, ClaudeOAuth, CredentialSource,
    };
    use crate::providers::claude::ClaudeError;

    #[test]
    fn oauth_urls_require_https_except_for_loopback_development() {
        for url in [
            "https://api.anthropic.com/api/oauth/usage",
            "https://oauth.example.invalid/v1/oauth/token",
            "http://localhost:8000/api/oauth/usage",
            "http://127.0.0.1:8000/v1/oauth/token",
            "http://[::1]:8000/v1/oauth/token",
        ] {
            assert!(super::parse_oauth_url(url).is_ok(), "{url}");
        }
        for url in [
            "http://oauth.example.invalid/api/oauth/usage",
            "http://oauth.example.invalid/v1/oauth/token",
            "http://localhost.example.invalid/v1/oauth/token",
            "http://192.0.2.1/v1/oauth/token",
            "http://[::2]/v1/oauth/token",
            "ftp://localhost/v1/oauth/token",
            "https://@example.invalid",
            "https://user@example.invalid",
            "https://user:password@example.invalid",
            "https://example.invalid/gateway?key=value",
            "https://example.invalid/gateway?",
            "https://example.invalid/gateway#fragment",
            "https://example.invalid/gateway#",
            "https:///example.invalid",
            "https:example.invalid/path://other",
            "https://",
            "not-a-url",
        ] {
            assert!(
                matches!(
                    super::parse_oauth_url(url),
                    Err(ClaudeError::InvalidOAuthUrl)
                ),
                "{url}"
            );
        }
    }

    #[test]
    fn usage_and_refresh_keep_gateway_prefixes_and_distinct_production_origins() {
        let config = super::ClaudeOAuthConfig::from_bases(
            "https://example.invalid/a%2Fb/gateway///",
            None,
            "client".into(),
        )
        .unwrap();
        assert_eq!(
            config.usage_url,
            "https://example.invalid/a%2Fb/gateway/api/oauth/usage"
        );
        assert_eq!(
            config.refresh_url,
            "https://example.invalid/a%2Fb/gateway/v1/oauth/token"
        );
        let config = super::ClaudeOAuthConfig::from_bases(
            super::DEFAULT_API_BASE,
            Some(super::DEFAULT_REFRESH_BASE),
            super::DEFAULT_CLIENT_ID.into(),
        )
        .unwrap();
        assert_eq!(
            config.usage_url,
            "https://api.anthropic.com/api/oauth/usage"
        );
        assert_eq!(
            config.refresh_url,
            "https://platform.claude.com/v1/oauth/token"
        );
        for (usage, refresh) in [
            ("https://example.invalid?q", None),
            (
                "https://example.invalid",
                Some("https://user@example.invalid"),
            ),
        ] {
            assert!(matches!(
                super::ClaudeOAuthConfig::from_bases(usage, refresh, "client".into()),
                Err(ClaudeError::InvalidOAuthUrl)
            ));
        }
    }

    #[test]
    fn parses_claude_credentials_and_hex_fallback() {
        let raw = br#"{"claudeAiOauth":{"accessToken":"placeholder","scopes":["user:profile"]}}"#;
        let parsed = parse_credentials(raw).unwrap();
        assert_eq!(
            parsed.claude_ai_oauth.unwrap().access_token.as_deref(),
            Some("placeholder")
        );
        let hex = raw
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let _: ClaudeCredentialsFile = parse_credentials(hex.as_bytes()).unwrap();
    }

    #[test]
    fn config_dir_scope_reads_only_its_own_credentials() {
        let directory = tempdir().unwrap();
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(
            first.join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"first-token"}}"#,
        )
        .unwrap();
        fs::write(
            second.join(".credentials.json"),
            br#"{"claudeAiOauth":{"accessToken":"second-token"}}"#,
        )
        .unwrap();

        let candidates = load_candidates_with_environment(
            &ClaudeCredentialScope::ConfigDir {
                path: first.clone(),
                keychain_literal: first.to_string_lossy().into_owned(),
            },
            Some("ambient-token".into()),
        );

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].access_token(), Some("first-token"));
    }

    #[test]
    fn credential_write_failures_are_typed_and_do_not_expose_tokens() {
        let directory = tempdir().unwrap();
        let blocked_parent = directory.path().join("not-a-directory");
        fs::write(&blocked_parent, b"block directory creation").unwrap();
        let mut credential = ClaudeCredential {
            oauth: ClaudeOAuth::default(),
            source: CredentialSource::File(blocked_parent.join("credentials.json")),
            document: ClaudeCredentialsFile::default(),
            inference_only: false,
        };
        let generation = ClaudeCredentialGeneration::from_candidates(&[credential.clone()]);

        let error = credential
            .update_and_save_with_generation(
                "secret-access".into(),
                Some("secret-refresh".into()),
                Some(3600.0),
                Utc::now().timestamp_millis(),
                &generation,
                || generation.clone(),
            )
            .unwrap_err();

        assert!(matches!(error, ClaudeError::AuthWrite));
        assert!(!error.to_string().contains("secret-access"));
        assert!(!error.to_string().contains("secret-refresh"));
    }

    #[test]
    fn atomic_credential_write_replaces_an_existing_file() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.json");
        fs::write(&path, b"old credential").unwrap();

        write_private_file_atomic(&path, b"new credential").unwrap();

        assert_eq!(fs::read(path).unwrap(), b"new credential");
    }

    #[test]
    fn credential_rotation_refuses_to_overwrite_a_changed_login() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("credentials.json");
        fs::write(&path, b"original credential").unwrap();
        let mut credential = ClaudeCredential {
            oauth: ClaudeOAuth {
                access_token: Some("account-a".into()),
                refresh_token: Some("refresh-a".into()),
                ..ClaudeOAuth::default()
            },
            source: CredentialSource::File(path.clone()),
            document: ClaudeCredentialsFile::default(),
            inference_only: false,
        };
        let expected = ClaudeCredentialGeneration::from_candidates(&[credential.clone()]);
        let changed = ClaudeCredential {
            oauth: ClaudeOAuth {
                access_token: Some("account-b".into()),
                refresh_token: Some("refresh-b".into()),
                ..ClaudeOAuth::default()
            },
            ..credential.clone()
        };
        let current = ClaudeCredentialGeneration::from_candidates(&[changed]);

        let error = credential
            .update_and_save_with_generation(
                "rotated-a".into(),
                Some("rotated-refresh-a".into()),
                Some(3600.0),
                Utc::now().timestamp_millis(),
                &expected,
                || current,
            )
            .unwrap_err();

        assert!(matches!(error, ClaudeError::CredentialsChanged));
        assert_eq!(credential.oauth.access_token.as_deref(), Some("account-a"));
        assert_eq!(fs::read(path).unwrap(), b"original credential");
    }

    #[test]
    fn credential_generation_tracks_order_source_and_complete_oauth_state() {
        let credential = |source: CredentialSource, access: &str, refresh: &str| ClaudeCredential {
            oauth: ClaudeOAuth {
                access_token: Some(access.into()),
                refresh_token: Some(refresh.into()),
                expires_at: Some(1.0),
                subscription_type: Some("pro".into()),
                rate_limit_tier: Some("tier-a".into()),
                scopes: Some(vec!["user:profile".into()]),
            },
            source,
            document: ClaudeCredentialsFile::default(),
            inference_only: false,
        };
        let file = credential(
            CredentialSource::File("credentials.json".into()),
            "access-a",
            "refresh-a",
        );
        let keychain = credential(
            CredentialSource::Keychain {
                service: "service".into(),
                account: "account".into(),
            },
            "access-b",
            "refresh-b",
        );
        let original =
            ClaudeCredentialGeneration::from_candidates(&[file.clone(), keychain.clone()]);

        assert_ne!(
            original,
            ClaudeCredentialGeneration::from_candidates(&[keychain.clone(), file.clone()])
        );
        let mut metadata_changed = file.clone();
        metadata_changed.oauth.rate_limit_tier = Some("tier-b".into());
        assert_ne!(
            original,
            ClaudeCredentialGeneration::from_candidates(&[metadata_changed, keychain.clone()])
        );
        let mut rotated = file;
        rotated.oauth.access_token = Some("rotated".into());
        let replaced = original.replacing(&rotated).unwrap();
        assert_eq!(
            replaced,
            ClaudeCredentialGeneration::from_candidates(&[rotated, keychain])
        );
    }

    #[test]
    fn cache_keys_partition_accounts_candidates_and_complete_login_generations() {
        let file = ClaudeCredential {
            oauth: ClaudeOAuth {
                access_token: Some("synthetic-access".into()),
                refresh_token: Some("synthetic-refresh".into()),
                ..ClaudeOAuth::default()
            },
            source: CredentialSource::File("login.json".into()),
            document: ClaudeCredentialsFile::default(),
            inference_only: false,
        };
        let keychain = ClaudeCredential {
            source: CredentialSource::Keychain {
                service: "service".into(),
                account: "account".into(),
            },
            ..file.clone()
        };
        let generation =
            ClaudeCredentialGeneration::from_candidates(&[file.clone(), keychain.clone()]);
        let key = generation.cache_key(&file, "card", "identity");
        assert_eq!(key.len(), 64);
        assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(key, generation.cache_key(&file, "cardi", "dentity"));
        assert_ne!(key, generation.cache_key(&file, "card", "other"));
        assert_ne!(key, generation.cache_key(&keychain, "card", "identity"));
        let mut changed = keychain;
        changed.oauth.expires_at = Some(123.0);
        let updated = generation.replacing(&changed).unwrap();
        assert_ne!(key, updated.cache_key(&file, "card", "identity"));
        changed.source = CredentialSource::File("other.json".into());
        let moved = ClaudeCredentialGeneration::from_candidates(&[file.clone(), changed]);
        assert_ne!(
            updated.cache_key(&file, "card", "identity"),
            moved.cache_key(&file, "card", "identity")
        );
    }

    #[test]
    fn credential_fingerprint_covers_the_complete_token_pair() {
        let credential = |access: &str, refresh: &str| ClaudeCredential {
            oauth: ClaudeOAuth {
                access_token: Some(access.into()),
                refresh_token: Some(refresh.into()),
                ..ClaudeOAuth::default()
            },
            source: CredentialSource::Environment,
            document: ClaudeCredentialsFile::default(),
            inference_only: false,
        };

        let original = credential("shared-access", "refresh-a").fingerprint();
        assert_eq!(
            original,
            credential("shared-access", "refresh-a").fingerprint()
        );
        assert_ne!(
            original,
            credential("shared-access", "refresh-b").fingerprint()
        );
        assert_ne!(
            original,
            credential("different-access", "refresh-a").fingerprint()
        );
    }

    #[test]
    fn desktop_detection_requires_token_cache_and_cookie_database() {
        let directory = tempdir().unwrap();
        let root = directory
            .path()
            .join("Library")
            .join("Application Support")
            .join("Claude");
        fs::create_dir_all(root.join("Network")).unwrap();

        assert!(!has_desktop_app_material_at(directory.path()));
        fs::write(
            root.join("config.json"),
            br#"{"oauth:tokenCacheV2":"encrypted-cache"}"#,
        )
        .unwrap();
        assert!(!has_desktop_app_material_at(directory.path()));

        fs::write(root.join("Network").join("Cookies"), b"sqlite").unwrap();
        assert!(has_desktop_app_material_at(directory.path()));
    }

    #[test]
    fn desktop_detection_rejects_empty_or_invalid_cache_documents() {
        let directory = tempdir().unwrap();
        let root = directory
            .path()
            .join("Library")
            .join("Application Support")
            .join("Claude");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Cookies"), b"sqlite").unwrap();

        fs::write(root.join("config.json"), br#"{"oauth:tokenCache":""}"#).unwrap();
        assert!(!has_desktop_app_material_at(directory.path()));
        fs::write(root.join("config.json"), b"not-json").unwrap();
        assert!(!has_desktop_app_material_at(directory.path()));
    }
}
