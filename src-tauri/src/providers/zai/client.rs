use std::time::Duration;

use reqwest::{
    blocking::{Client, RequestBuilder},
    header::{HeaderValue, AUTHORIZATION},
    redirect::Policy,
    StatusCode,
};
use serde_json::Value;

use super::{Region, ZaiError};

#[derive(Debug)]
pub struct ZaiResponse {
    pub status: StatusCode,
    pub body: Value,
}

pub struct ZaiClient {
    client: Client,
    pub(super) region: Region,
    subscription_url: String,
    quota_url: String,
}

impl ZaiClient {
    pub(super) fn new(region: Region) -> Result<Self, ZaiError> {
        let base = match region {
            Region::Global => "https://api.z.ai",
            Region::China => "https://open.bigmodel.cn",
        };
        Self::with_endpoints(
            region,
            format!("{base}/api/biz/subscription/list"),
            format!("{base}/api/monitor/usage/quota/limit"),
            Duration::from_secs(15),
        )
    }

    fn with_endpoints(
        region: Region,
        subscription_url: String,
        quota_url: String,
        timeout: Duration,
    ) -> Result<Self, ZaiError> {
        let builder = Client::builder().redirect(Policy::none());
        #[cfg(test)]
        let builder = builder.no_proxy();
        let client = builder
            .connect_timeout(Duration::from_secs(8))
            .timeout(timeout)
            .user_agent(concat!("TokenLedger OMP/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| ZaiError::ConnectionFailed)?;
        Ok(Self {
            client,
            region,
            subscription_url,
            quota_url,
        })
    }

    pub fn fetch_quota(&self, api_key: &str) -> Result<ZaiResponse, ZaiError> {
        self.fetch(&self.quota_url, api_key, "quota")
    }

    pub fn fetch_subscription(&self, api_key: &str) -> Result<ZaiResponse, ZaiError> {
        self.fetch(&self.subscription_url, api_key, "subscription")
    }

    fn request(&self, url: &str, api_key: &str) -> Result<RequestBuilder, ZaiError> {
        let request = self.client.get(url).header("Accept", "application/json");
        match self.region {
            Region::Global => Ok(request.bearer_auth(api_key)),
            Region::China => {
                let mut key = HeaderValue::from_str(api_key).map_err(|_| ZaiError::InvalidKey)?;
                key.set_sensitive(true);
                Ok(request.header(AUTHORIZATION, key))
            }
        }
    }

    fn fetch(&self, url: &str, api_key: &str, endpoint: &str) -> Result<ZaiResponse, ZaiError> {
        let started = std::time::Instant::now();
        let response = self.request(url, api_key)?.send().map_err(|_| {
            crate::app_warn!("http", "zai {endpoint} request failed (transport)");
            ZaiError::ConnectionFailed
        })?;
        let status = response.status();
        crate::app_debug!(
            "http",
            "zai {endpoint} HTTP {} ({}ms)",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        let text = response.text().map_err(|_| ZaiError::InvalidResponse)?;
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok(ZaiResponse { status, body })
    }
}

#[cfg(test)]
impl ZaiClient {
    pub(super) fn for_test(
        region: Region,
        subscription_url: &str,
        quota_url: &str,
        timeout: Duration,
    ) -> Self {
        Self::with_endpoints(region, subscription_url.into(), quota_url.into(), timeout).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::{io::ErrorKind, net::TcpListener, time::Duration};

    use super::{Region, ZaiClient, AUTHORIZATION};
    use crate::providers::test_http;

    #[test]
    fn both_requests_are_bound_to_the_selected_host_and_authorization_scheme() {
        assert_eq!(Region::configured(None), Ok(Region::Global));
        for (value, base, authorization) in [
            ("global", "https://api.z.ai", "Bearer synthetic-key"),
            (" CN ", "https://open.bigmodel.cn", "synthetic-key"),
        ] {
            let region = Region::configured(Some(value.as_ref())).unwrap();
            let client = ZaiClient::new(region).unwrap();
            for (url, path) in [
                (&client.quota_url, "/api/monitor/usage/quota/limit"),
                (&client.subscription_url, "/api/biz/subscription/list"),
            ] {
                let request = client
                    .request(url, "synthetic-key")
                    .unwrap()
                    .build()
                    .unwrap();
                assert_eq!(request.url().as_str(), format!("{base}{path}"));
                assert_eq!(request.headers()[AUTHORIZATION], authorization);
                assert!(request.headers()[AUTHORIZATION].is_sensitive());
            }
        }
    }

    #[test]
    fn neither_endpoint_follows_redirects_even_on_the_same_host() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let location = format!("http://{}/redirected", target.local_addr().unwrap());
        let redirect = || test_http::serve_once(307, &[("Location", &location)], "{}");
        for region in [Region::Global, Region::China] {
            let client =
                ZaiClient::for_test(region, &redirect(), &redirect(), Duration::from_secs(1));
            assert_eq!(client.fetch_quota("synthetic-key").unwrap().status, 307);
            assert_eq!(
                client.fetch_subscription("synthetic-key").unwrap().status,
                307
            );
            assert_eq!(target.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        }
    }
}
