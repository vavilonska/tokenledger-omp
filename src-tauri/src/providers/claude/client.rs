use std::{
    net::{Ipv4Addr, Ipv6Addr},
    time::{Duration, SystemTime},
};

use reqwest::{
    blocking::{Client, ClientBuilder, RequestBuilder, Response},
    header::RETRY_AFTER,
    redirect::Policy,
    Method, StatusCode, Url,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    auth::{oauth_loopback, oauth_url_is_secure, parse_oauth_url, ClaudeOAuthConfig},
    ClaudeError,
};

const OAUTH_SCOPES: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

#[derive(Debug, Deserialize)]
pub struct ClaudeRefreshResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: Option<f64>,
}

#[derive(Clone)]
pub struct ClaudeClient {
    remote: Client,
    timeout: Duration,
}

impl ClaudeClient {
    pub fn new() -> Result<Self, ClaudeError> {
        Self::with_timeout(Duration::from_secs(15))
    }

    fn with_timeout(timeout: Duration) -> Result<Self, ClaudeError> {
        let default_redirect_policy = Policy::default();
        Ok(Self {
            timeout,
            remote: Client::builder()
                .timeout(timeout)
                .https_only(true)
                .redirect(Policy::custom(move |attempt| {
                    if attempt
                        .previous()
                        .first()
                        .is_some_and(|origin| allow_remote_redirect(origin, attempt.url()))
                    {
                        default_redirect_policy.redirect(attempt)
                    } else {
                        attempt.error("Claude OAuth redirect rejected")
                    }
                }))
                .build()
                .map_err(|_| ClaudeError::ConnectionFailed)?,
        })
    }

    fn request(&self, method: Method, endpoint: &str) -> Result<RequestBuilder, ClaudeError> {
        let url = parse_oauth_url(endpoint)?;
        if !oauth_loopback(&url) {
            return Ok(self.remote.request(method, url));
        }
        let local = loopback_client(Client::builder().timeout(self.timeout), &url)?;
        Ok(local.request(method, url))
    }

    pub fn fetch_usage(
        &self,
        token: &str,
        config: &ClaudeOAuthConfig,
    ) -> Result<(StatusCode, Value, Option<u64>), ClaudeError> {
        let started = std::time::Instant::now();
        let response = self
            .request(Method::GET, &config.usage_url)?
            .bearer_auth(token.trim())
            .header("Accept", "application/json")
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("User-Agent", "claude-code/2.1.69")
            .send()
            .map_err(|_| {
                crate::app_warn!("http", "claude usage request failed (transport)");
                ClaudeError::ConnectionFailed
            })?;
        let status = response.status();
        crate::app_debug!(
            "http",
            "claude usage HTTP {} ({}ms)",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        let retry_after = retry_after(&response);
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(ClaudeError::RateLimited(retry_after));
        }
        let body = if status.is_success() {
            response.json().map_err(|_| ClaudeError::InvalidResponse)?
        } else {
            Value::Null
        };
        Ok((status, body, retry_after))
    }

    pub fn refresh_token(
        &self,
        token: &str,
        config: &ClaudeOAuthConfig,
    ) -> Result<ClaudeRefreshResponse, ClaudeError> {
        let started = std::time::Instant::now();
        crate::app_info!("auth:claude", "token refresh attempt");
        let response = self
            .request(Method::POST, &config.refresh_url)?
            .json(&json!({
                "grant_type": "refresh_token",
                "refresh_token": token,
                "client_id": config.client_id,
                "scope": OAUTH_SCOPES
            }))
            .send()
            .map_err(|_| {
                crate::app_warn!("auth:claude", "token refresh failed (transport)");
                ClaudeError::ConnectionFailed
            })?;
        let status = response.status();
        crate::app_debug!(
            "http",
            "claude token refresh HTTP {} ({}ms)",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(ClaudeError::RateLimited(retry_after(&response)));
        }
        if !status.is_success() {
            if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::BAD_REQUEST) {
                let body = response.json::<Value>().ok();
                let code = body.as_ref().and_then(|body| {
                    body.get("error")
                        .and_then(Value::as_str)
                        .or_else(|| body.get("error_description").and_then(Value::as_str))
                });
                if code == Some("invalid_grant") {
                    return Err(ClaudeError::SessionExpired);
                }
            }
            return Err(ClaudeError::RequestFailed(status.as_u16()));
        }
        let refreshed: ClaudeRefreshResponse =
            response.json().map_err(|_| ClaudeError::InvalidResponse)?;
        if refreshed.access_token.trim().is_empty() {
            return Err(ClaudeError::TokenExpired);
        }
        crate::app_info!("auth:claude", "token refresh succeeded");
        Ok(refreshed)
    }
}

fn loopback_client(mut builder: ClientBuilder, url: &Url) -> Result<Client, ClaudeError> {
    // Literal loopback IPs already select the exact address. Pin names locally for
    // both HTTP and HTTPS, without consulting system proxy or DNS configuration.
    if let Some(domain) = url.domain() {
        builder = builder.resolve_to_addrs(
            domain,
            &[
                (Ipv4Addr::LOCALHOST, 0).into(),
                (Ipv6Addr::LOCALHOST, 0).into(),
            ],
        );
    }
    builder
        .no_proxy()
        .redirect(Policy::custom(|attempt| {
            attempt.error("Claude loopback redirects are disabled")
        }))
        .build()
        .map_err(|_| ClaudeError::ConnectionFailed)
}

fn allow_remote_redirect(origin: &Url, target: &Url) -> bool {
    // 307 and 308 can replay the entire refresh POST, not just its headers.
    origin.scheme() == "https"
        && !oauth_loopback(origin)
        && target.scheme() == "https"
        && origin.host_str() == target.host_str()
        && origin.port() == target.port()
        && oauth_url_is_secure(target)
}

fn retry_after(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(RETRY_AFTER)?
        .to_str()
        .ok()
        .and_then(|value| parse_retry_after(value, SystemTime::now()))
}

fn parse_retry_after(value: &str, now: SystemTime) -> Option<u64> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(value.parse().unwrap_or(u64::MAX));
    }
    let delay = httpdate::parse_http_date(value)
        .ok()?
        .duration_since(now)
        .unwrap_or_default();
    Some(delay.as_secs() + u64::from(delay.subsec_nanos() != 0))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        thread,
        time::{Duration, SystemTime},
    };

    use chrono::{TimeZone, Utc};
    use reqwest::{StatusCode, Url};

    use super::{allow_remote_redirect, loopback_client, parse_retry_after, ClaudeClient};
    use crate::providers::{
        claude::{auth::ClaudeOAuthConfig, ClaudeError},
        test_http,
    };

    fn config(base: &str) -> ClaudeOAuthConfig {
        ClaudeOAuthConfig {
            usage_url: format!("{base}/usage"),
            refresh_url: format!("{base}/token"),
            client_id: "test-client".into(),
        }
    }

    #[test]
    fn usage_success_reads_json_and_retry_after() {
        let base = test_http::serve_once(200, &[("retry-after", "120")], r#"{"plan":"max"}"#);
        let (status, body, retry_after) = ClaudeClient::new()
            .unwrap()
            .fetch_usage("secret-token", &config(&base))
            .unwrap();

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["plan"], "max");
        assert_eq!(retry_after, Some(120));
    }

    #[test]
    fn invalid_config_is_rejected_before_usage_or_refresh_without_echoing_urls() {
        let client = ClaudeClient::new().unwrap();
        for url in [
            "http://secret-host.invalid",
            "https://secret@example.invalid",
            "https://example.invalid?key=secret",
            "https://example.invalid#secret",
        ] {
            let config = config(url);
            for error in [
                client.fetch_usage("secret-token", &config).unwrap_err(),
                client.refresh_token("secret-refresh", &config).unwrap_err(),
            ] {
                assert!(matches!(error, ClaudeError::InvalidOAuthUrl));
                assert!(!error.to_string().contains("secret"));
                assert!(!error.to_string().contains("://"));
            }
        }
    }

    #[test]
    fn remote_redirects_require_the_original_https_origin_and_clean_target() {
        let origin = Url::parse("https://example.invalid:443/gateway").unwrap();
        assert!(allow_remote_redirect(
            &origin,
            &Url::parse("https://example.invalid/another/path").unwrap()
        ));
        for target in [
            "http://example.invalid/token",
            "http://127.0.0.1/token",
            "https://example.invalid:8443/token",
            "https://other.example.invalid/token",
            "https://user@example.invalid/token",
            "https://example.invalid/token?secret",
            "https://example.invalid/token#secret",
        ] {
            assert!(!allow_remote_redirect(
                &origin,
                &Url::parse(target).unwrap()
            ));
        }
        let local = Url::parse("https://localhost/token").unwrap();
        assert!(!allow_remote_redirect(&local, &local));
    }

    #[test]
    fn credential_requests_reject_remote_plaintext_redirects() {
        let client = ClaudeClient::new().unwrap();
        for refresh in [false, true] {
            let base = test_http::serve_once(
                307,
                &[("location", "http://oauth.example.invalid/credentials")],
                "",
            );
            let error = if refresh {
                client
                    .refresh_token("secret-refresh", &config(&base))
                    .unwrap_err()
            } else {
                client
                    .fetch_usage("secret-token", &config(&base))
                    .unwrap_err()
            };
            assert!(matches!(error, ClaudeError::ConnectionFailed));
            assert!(!error.to_string().contains("secret-"));
        }
    }

    #[test]
    fn plaintext_redirects_fail_at_the_policy_boundary_before_dns_or_connection() {
        let client = ClaudeClient::new().unwrap();
        for method in [reqwest::Method::GET, reqwest::Method::POST] {
            let base = test_http::serve_once(
                307,
                &[("location", "http://oauth.example.invalid/credentials")],
                "",
            );
            let error = client
                .request(method, &base)
                .unwrap()
                .bearer_auth("local-test-token")
                .json(&serde_json::json!({"refresh_token": "local-test-refresh"}))
                .send()
                .unwrap_err();
            assert!(error.is_redirect(), "{error}");
            assert!(!error.is_connect(), "{error}");
        }
    }

    #[test]
    fn localhost_ignores_proxy_and_non_default_resolver_overrides() {
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let base = test_http::serve_once(200, &[], "direct").replace("127.0.0.1", "localhost");
        let url = Url::parse(&base).unwrap();
        let builder = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(2))
            .proxy(reqwest::Proxy::all(format!("http://{}", proxy.local_addr().unwrap())).unwrap())
            .resolve("localhost", "127.0.0.2:0".parse().unwrap());
        let client = loopback_client(builder, &url).unwrap();
        assert_eq!(client.get(url).send().unwrap().text().unwrap(), "direct");
        assert_eq!(
            proxy.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn loopback_rejects_redirects_without_replaying_usage_or_refresh() {
        let sink = TcpListener::bind("127.0.0.1:0").unwrap();
        sink.set_nonblocking(true).unwrap();
        let destination = format!("http://{}/secret", sink.local_addr().unwrap());
        let client = ClaudeClient::with_timeout(Duration::from_secs(2)).unwrap();
        for status in [307, 308] {
            for refresh in [false, true] {
                let source = test_http::serve_once(status, &[("location", &destination)], "")
                    .replace("127.0.0.1", "localhost");
                let error = if refresh {
                    client
                        .refresh_token("secret-refresh", &config(&source))
                        .unwrap_err()
                } else {
                    client
                        .fetch_usage("secret-token", &config(&source))
                        .unwrap_err()
                };
                assert!(matches!(error, ClaudeError::ConnectionFailed));
                assert!(!error.to_string().contains("secret"));
                assert_eq!(
                    sink.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
            }
        }
    }

    #[test]
    fn loopback_gateway_receives_scoped_usage_and_oauth_refresh_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!(
            "http://localhost:{}/gateway/",
            listener.local_addr().unwrap().port()
        );
        let server = thread::spawn(move || {
            for refresh in [false, true] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
                }
                let headers = headers.to_ascii_lowercase();
                let response = if refresh {
                    assert!(headers.starts_with("post /gateway/v1/oauth/token "));
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    let mut bytes = vec![0; length];
                    reader.read_exact(&mut bytes).unwrap();
                    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(body["grant_type"], "refresh_token");
                    assert_eq!(body["client_id"], "test-client");
                    assert_eq!(body["refresh_token"], "synthetic-refresh");
                    r#"{"access_token":"rotated","refresh_token":"next","expires_in":3600}"#
                } else {
                    assert!(headers.starts_with("get /gateway/api/oauth/usage "));
                    assert!(headers.contains("\r\nauthorization: bearer synthetic-access\r\n"));
                    r#"{"plan":"max"}"#
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
        });
        let client = ClaudeClient::new().unwrap();
        let config = ClaudeOAuthConfig::from_bases(&base, None, "test-client".into()).unwrap();
        let (_, body, _) = client.fetch_usage("synthetic-access", &config).unwrap();
        assert_eq!(body["plan"], "max");
        let refreshed = client.refresh_token("synthetic-refresh", &config).unwrap();
        assert_eq!(refreshed.access_token, "rotated");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("next"));
        assert_eq!(refreshed.expires_in, Some(3600.0));
        server.join().unwrap();
    }

    #[test]
    fn usage_and_refresh_preserve_rate_limits_without_requiring_json() {
        let client = ClaudeClient::new().unwrap();
        for (body, header, expected) in [
            ("", Some("120"), Some(120)),
            ("<html>busy</html>", Some("invalid"), None),
            (r#"{"error":"slow_down"}"#, None, None),
            ("busy", Some("Wed, 21 Oct 2015 07:28:00 GMT"), Some(0)),
        ] {
            let headers = header.map(|value| ("Retry-After", value));
            for refresh in [false, true] {
                let base = test_http::serve_once(429, headers.as_slice(), body);
                let error = if refresh {
                    client
                        .refresh_token("synthetic-refresh", &config(&base))
                        .unwrap_err()
                } else {
                    client
                        .fetch_usage("synthetic-access", &config(&base))
                        .unwrap_err()
                };
                assert!(matches!(error, ClaudeError::RateLimited(seconds) if seconds == expected));
            }
        }
    }

    #[test]
    fn non_json_usage_failures_preserve_status_for_oauth_rotation() {
        let client = ClaudeClient::new().unwrap();
        for status in [401, 403, 500] {
            let base = test_http::serve_once(status, &[], "<html>failure</html>");
            let (actual, body, _) = client
                .fetch_usage("synthetic-access", &config(&base))
                .unwrap();
            assert_eq!(actual.as_u16(), status);
            assert!(body.is_null());
        }
    }

    #[test]
    fn malformed_usage_and_timeout_return_safe_errors() {
        let malformed = test_http::serve_once(200, &[], "secret-token: not-json");
        let error = ClaudeClient::new()
            .unwrap()
            .fetch_usage("secret-token", &config(&malformed))
            .unwrap_err();
        assert!(matches!(error, ClaudeError::InvalidResponse));
        assert!(!error.to_string().contains("secret-token"));

        let timeout = test_http::serve_once_after(
            test_http::TIMEOUT_TEST_RESPONSE_DELAY,
            200,
            &[],
            r#"{"plan":"max"}"#,
        );
        let error = ClaudeClient::with_timeout(test_http::TIMEOUT_TEST_CLIENT_LIMIT)
            .unwrap()
            .fetch_usage("secret-token", &config(&timeout))
            .unwrap_err();
        assert!(matches!(error, ClaudeError::ConnectionFailed));
        assert!(!error.to_string().contains("secret-token"));
    }

    #[test]
    fn refresh_recognizes_invalid_grant() {
        let forbidden = test_http::serve_once(400, &[], r#"{"error":"invalid_grant"}"#);
        assert!(matches!(
            ClaudeClient::new()
                .unwrap()
                .refresh_token("secret-refresh", &config(&forbidden)),
            Err(ClaudeError::SessionExpired)
        ));
    }

    #[test]
    fn refresh_does_not_misclassify_an_unrecognized_400_as_expired() {
        let base = test_http::serve_once(400, &[], "<html>Bad Gateway</html>");
        assert!(matches!(
            ClaudeClient::new()
                .unwrap()
                .refresh_token("secret-refresh", &config(&base)),
            Err(ClaudeError::RequestFailed(400))
        ));
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now: SystemTime = Utc.with_ymd_and_hms(2015, 10, 21, 7, 27, 0).unwrap().into();
        assert_eq!(parse_retry_after("120", now), Some(120));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", now),
            Some(60)
        );
        assert_eq!(parse_retry_after(" 0 ", now), Some(0));
        assert_eq!(
            parse_retry_after("18446744073709551616", now),
            Some(u64::MAX)
        );
        for value in ["", "+1", "-1", "1.0", "10 seconds", "not a date"] {
            assert_eq!(parse_retry_after(value, now), None);
        }
        for date in [
            "Wednesday, 21-Oct-15 07:28:00 GMT",
            "Wed Oct 21 07:28:00 2015",
            "Wed, 21 Oct 2015 07:28:00 GMT",
        ] {
            assert_eq!(
                parse_retry_after(date, now + Duration::from_millis(999)),
                Some(60)
            );
            assert_eq!(
                parse_retry_after(date, now + Duration::from_secs(61)),
                Some(0)
            );
        }
    }
}
