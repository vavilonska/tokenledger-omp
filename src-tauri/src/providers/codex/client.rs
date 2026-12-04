use std::{collections::HashMap, time::Duration};

use reqwest::{
    blocking::{Client, ClientBuilder},
    header::HeaderMap,
    StatusCode,
};
use serde::Deserialize;
use serde_json::Value;

use super::CodexError;

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const RESET_CREDITS_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
const CONSUME_RESET_CREDIT_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";

#[derive(Debug, Clone)]
pub struct UsageResponse {
    pub status: StatusCode,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

#[derive(Debug, Deserialize)]
pub struct TokenRefresh {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
}

pub struct CodexClient {
    client: Client,
    refresh_url: String,
    usage_url: String,
    reset_credits_url: String,
    consume_reset_credit_url: String,
}

impl CodexClient {
    pub fn new() -> Result<Self, CodexError> {
        Self::with_endpoints(
            Client::builder(),
            USAGE_URL,
            RESET_CREDITS_URL,
            CONSUME_RESET_CREDIT_URL,
            REFRESH_URL,
            Duration::from_secs(15),
        )
    }

    fn with_endpoints(
        builder: ClientBuilder,
        usage_url: &str,
        reset_credits_url: &str,
        consume_reset_credit_url: &str,
        refresh_url: &str,
        timeout: Duration,
    ) -> Result<Self, CodexError> {
        let client = builder
            .connect_timeout(Duration::from_secs(8))
            .timeout(timeout)
            .user_agent(concat!("TokenLedger OMP/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| CodexError::ConnectionFailed)?;
        Ok(Self {
            client,
            refresh_url: refresh_url.to_owned(),
            usage_url: usage_url.to_owned(),
            reset_credits_url: reset_credits_url.to_owned(),
            consume_reset_credit_url: consume_reset_credit_url.to_owned(),
        })
    }

    pub fn fetch_usage(
        &self,
        access_token: &str,
        account_id: Option<&str>,
    ) -> Result<UsageResponse, CodexError> {
        let started = std::time::Instant::now();
        let mut request = self
            .client
            .get(&self.usage_url)
            .bearer_auth(access_token)
            .header("Accept", "application/json");
        if let Some(account_id) = account_id.filter(|value| !value.is_empty()) {
            request = request.header("ChatGPT-Account-Id", account_id);
        }
        let response = request.send().map_err(|_| {
            crate::app_warn!("http", "codex usage request failed (transport)");
            CodexError::ConnectionFailed
        })?;
        let status = response.status();
        crate::app_debug!(
            "http",
            "codex usage HTTP {} ({}ms)",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        let headers = normalized_headers(response.headers());
        let text = response.text().map_err(|_| CodexError::InvalidResponse)?;
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status.is_success() && body.is_null() {
            return Err(CodexError::InvalidResponse);
        }
        Ok(UsageResponse {
            status,
            headers,
            body,
        })
    }

    pub fn fetch_reset_credits(
        &self,
        access_token: &str,
        account_id: Option<&str>,
    ) -> Result<UsageResponse, CodexError> {
        let started = std::time::Instant::now();
        let mut request = self
            .client
            .get(&self.reset_credits_url)
            .bearer_auth(access_token)
            .header("Accept", "application/json")
            .header("OpenAI-Beta", "codex-1")
            .header("originator", "Codex Desktop");
        if let Some(account_id) = account_id.filter(|value| !value.is_empty()) {
            request = request.header("ChatGPT-Account-Id", account_id);
        }
        let response = request.send().map_err(|_| {
            crate::app_warn!("http", "codex reset-credit request failed (transport)");
            CodexError::ConnectionFailed
        })?;
        let status = response.status();
        crate::app_debug!(
            "http",
            "codex reset-credit HTTP {} ({}ms)",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        let headers = normalized_headers(response.headers());
        let text = response.text().map_err(|_| CodexError::InvalidResponse)?;
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status.is_success() && body.is_null() {
            return Err(CodexError::InvalidResponse);
        }
        Ok(UsageResponse {
            status,
            headers,
            body,
        })
    }

    pub fn consume_reset_credit(
        &self,
        access_token: &str,
        account_id: Option<&str>,
        credit_id: &str,
        redeem_request_id: &str,
    ) -> Result<UsageResponse, CodexError> {
        let started = std::time::Instant::now();
        let mut request = self
            .client
            .post(&self.consume_reset_credit_url)
            .bearer_auth(access_token)
            .header("Accept", "application/json")
            .header("OpenAI-Beta", "codex-1")
            .header("originator", "Codex Desktop")
            .json(&serde_json::json!({
                "credit_id": credit_id,
                "redeem_request_id": redeem_request_id,
            }));
        if let Some(account_id) = account_id.filter(|value| !value.is_empty()) {
            request = request.header("ChatGPT-Account-Id", account_id);
        }
        let response = request.send().map_err(|_| {
            crate::app_warn!("http", "codex reset-credit consume failed (transport)");
            CodexError::ConnectionFailed
        })?;
        let status = response.status();
        crate::app_debug!(
            "http",
            "codex reset-credit consume HTTP {} ({}ms)",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        let headers = normalized_headers(response.headers());
        let text = response.text().map_err(|_| CodexError::InvalidResponse)?;
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok(UsageResponse {
            status,
            headers,
            body,
        })
    }

    pub fn refresh_token(&self, refresh_token: &str) -> Result<TokenRefresh, CodexError> {
        let started = std::time::Instant::now();
        crate::app_info!("auth:codex", "token refresh attempt");
        let response = self
            .client
            .post(&self.refresh_url)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", CLIENT_ID),
                ("refresh_token", refresh_token),
            ])
            .send()
            .map_err(|_| {
                crate::app_warn!("auth:codex", "token refresh failed (transport)");
                CodexError::ConnectionFailed
            })?;
        let status = response.status();
        crate::app_debug!(
            "http",
            "codex token refresh HTTP {} ({}ms)",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        let body: Value = response.json().map_err(|_| {
            if status.is_success() {
                CodexError::InvalidResponse
            } else {
                CodexError::RequestFailed(status.as_u16())
            }
        })?;

        if !status.is_success() {
            let code = oauth_error_code(&body);
            return Err(match code.as_deref() {
                Some("refresh_token_expired") => CodexError::SessionExpired,
                Some("refresh_token_reused") => CodexError::TokenConflict,
                Some("refresh_token_invalidated") => CodexError::TokenRevoked,
                _ => CodexError::RequestFailed(status.as_u16()),
            });
        }
        let refreshed: TokenRefresh =
            serde_json::from_value(body).map_err(|_| CodexError::InvalidResponse)?;
        if refreshed.access_token.is_empty() {
            return Err(CodexError::SessionExpired);
        }
        crate::app_info!("auth:codex", "token refresh succeeded");
        Ok(refreshed)
    }
}

fn normalized_headers(headers: &HeaderMap) -> HashMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_ascii_lowercase(), value.to_owned()))
        })
        .collect()
}

fn oauth_error_code(body: &Value) -> Option<String> {
    body.get("error")
        .and_then(|error| {
            error
                .as_str()
                .or_else(|| error.get("code").and_then(Value::as_str))
                .or_else(|| error.get("error").and_then(Value::as_str))
        })
        .or_else(|| body.get("code").and_then(Value::as_str))
        .map(str::to_owned)
}

#[cfg(test)]
pub(super) mod test_support {
    use std::{
        io::{ErrorKind, Read, Write},
        net::TcpListener,
        sync::mpsc,
        thread::{self, JoinHandle},
        time::Duration,
    };

    use reqwest::{blocking::Client, StatusCode};
    use serde_json::Value;

    use super::CodexClient;

    pub fn loopback_client(base: &str, timeout: Duration) -> CodexClient {
        CodexClient::with_endpoints(
            Client::builder().no_proxy(),
            &format!("{base}/usage"),
            &format!("{base}/reset-credits"),
            &format!("{base}/reset-credits/consume"),
            &format!("{base}/token"),
            timeout,
        )
        .unwrap()
    }

    pub struct TestServer {
        base: String,
        stop: mpsc::Sender<()>,
        worker: JoinHandle<Vec<String>>,
    }

    impl TestServer {
        pub fn start(
            mut respond: impl FnMut(&str) -> (StatusCode, Value) + Send + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let (stop, stopped) = mpsc::channel();
            let worker = thread::spawn(move || {
                let mut requests = Vec::new();
                loop {
                    let (mut stream, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            if stopped.recv_timeout(Duration::from_millis(2))
                                != Err(mpsc::RecvTimeoutError::Timeout)
                            {
                                return requests;
                            }
                            continue;
                        }
                        Err(error) => panic!("loopback accept failed: {error}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let request = read_request(&mut stream);
                    let (status, body) = respond(&request);
                    requests.push(request);
                    let body = body.to_string();
                    write!(
                        stream,
                        "HTTP/1.1 {} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                        status.as_u16(),
                        body.len(),
                    )
                    .unwrap();
                }
            });
            Self {
                base: format!("http://{address}"),
                stop,
                worker,
            }
        }

        pub fn client(&self) -> CodexClient {
            loopback_client(&self.base, Duration::from_secs(1))
        }

        pub fn finish(self) -> Vec<String> {
            drop(self.stop);
            self.worker.join().unwrap()
        }
    }

    pub fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request
            .lines()
            .skip(1)
            .take_while(|line| !line.is_empty())
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name).then(|| value.trim())
            })
    }

    fn read_request(stream: &mut impl Read) -> String {
        let mut request = Vec::new();
        loop {
            let mut chunk = [0_u8; 1024];
            let count = stream.read(&mut chunk).unwrap();
            assert_ne!(count, 0, "incomplete loopback request");
            request.extend_from_slice(&chunk[..count]);
            let text = String::from_utf8_lossy(&request);
            let Some(header_end) = text.find("\r\n\r\n") else {
                continue;
            };
            let content_length = header(&text[..header_end], "Content-Length")
                .map(|value| value.parse::<usize>().unwrap())
                .unwrap_or_default();
            if request.len() >= header_end + 4 + content_length {
                return text.into_owned();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use reqwest::StatusCode;
    use serde_json::json;

    use super::{
        test_support::{header, loopback_client, TestServer},
        CodexClient,
    };
    use crate::providers::{codex::CodexError, test_http};

    fn client(base: &str) -> CodexClient {
        loopback_client(base, Duration::from_secs(1))
    }

    #[test]
    fn usage_success_preserves_status_headers_and_json() {
        let base = test_http::serve_once(200, &[("x-test-quota", "42")], r#"{"plan":"plus"}"#);
        let response = client(&base)
            .fetch_usage("secret-token", Some("account-id"))
            .unwrap();

        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(
            response.headers.get("x-test-quota").map(String::as_str),
            Some("42")
        );
        assert_eq!(response.body["plan"], "plus");
    }

    #[test]
    fn malformed_success_body_is_rejected_without_exposing_it() {
        let base = test_http::serve_once(200, &[], "secret-token: not-json");
        let error = client(&base).fetch_usage("secret-token", None).unwrap_err();

        assert!(matches!(error, CodexError::InvalidResponse));
        assert!(!error.to_string().contains("secret-token"));
    }

    #[test]
    fn reset_credit_consume_targets_one_credit_with_an_idempotency_key() {
        let server = TestServer::start(|_| (StatusCode::OK, json!({"code": "reset"})));
        let response = server
            .client()
            .consume_reset_credit("secret-token", Some("account-id"), "credit-1", "redeem-1")
            .unwrap();
        assert_eq!(response.body["code"], "reset");

        let requests = server.finish();
        let [request] = requests.as_slice() else {
            panic!("expected exactly one consume request");
        };
        assert!(request.starts_with("POST /reset-credits/consume HTTP/1.1"));
        assert!(request.contains("\"credit_id\":\"credit-1\""));
        assert!(request.contains("\"redeem_request_id\":\"redeem-1\""));
        assert_eq!(header(request, "OpenAI-Beta"), Some("codex-1"));
        assert_eq!(header(request, "ChatGPT-Account-Id"), Some("account-id"));
    }

    #[test]
    fn refresh_maps_expired_login_and_rate_limits() {
        let expired =
            test_http::serve_once(401, &[], r#"{"error":{"code":"refresh_token_expired"}}"#);
        assert!(matches!(
            client(&expired).refresh_token("secret-refresh"),
            Err(CodexError::SessionExpired)
        ));

        let limited = test_http::serve_once(429, &[], r#"{"error":"rate_limited"}"#);
        assert!(matches!(
            client(&limited).refresh_token("secret-refresh"),
            Err(CodexError::RequestFailed(429))
        ));
    }

    #[test]
    fn request_timeout_becomes_a_safe_connection_error() {
        let base = test_http::serve_once_after(
            test_http::TIMEOUT_TEST_RESPONSE_DELAY,
            200,
            &[],
            r#"{"plan":"plus"}"#,
        );
        let client = loopback_client(&base, test_http::TIMEOUT_TEST_CLIENT_LIMIT);
        let error = client.fetch_usage("secret-token", None).unwrap_err();

        assert!(matches!(error, CodexError::ConnectionFailed));
        assert!(!error.to_string().contains("secret-token"));
    }
}
