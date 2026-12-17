// Licensed to the Apache Software Foundation (ASF) under one
// or more contributor license agreements.  See the NOTICE file
// distributed with this work for additional information
// regarding copyright ownership.  The ASF licenses this file
// to you under the Apache License, Version 2.0 (the
// "License"); you may not use this file except in compliance
// with the License.  You may obtain a copy of the License at
//
//   http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing,
// software distributed under the License is distributed on an
// "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
// KIND, either express or implied.  See the License for the
// specific language governing permissions and limitations
// under the License.

//! HTTP connections and endpoint selection for publishing and registration.

use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;

use super::codec::uri;
use crate::common::loadbalance::LoadBalanceSelector;
use crate::config::HttpConfig;
use crate::error::{Error, Result};

/// Default connection pool size (mirrors the Java SDK).
const DEFAULT_POOL_SIZE: usize = 30;
/// Default idle connection eviction (seconds).
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 10;

/// Whether a failed control operation can have changed Runtime state.
/// Keep this distinction private, preserving the original public error.
pub(super) enum RequestFailure {
    Unchanged(Error),
    Unconfirmed(Error),
}

impl RequestFailure {
    pub(super) fn into_error(self) -> Error {
        match self {
            Self::Unchanged(error) | Self::Unconfirmed(error) => error,
        }
    }
}

/// A load-balanced HTTP client for one or more EventMesh Runtime nodes.
///
/// Clones share configuration, endpoint selection and the optional publish
/// connection pool. Each subscribe, unsubscribe and heartbeat request opens
/// a fresh connection to the registration's selected node.
#[derive(Clone)]
pub struct HttpClient {
    inner: Arc<Inner>,
}

struct Inner {
    publish: Client,
    control: Client,
    config: HttpConfig,
    selector: LoadBalanceSelector,
    endpoints: Box<[reqwest::Url]>,
}

impl HttpClient {
    /// Build an HTTP client and selector shared by all roles.
    ///
    /// Configure the final Runtime endpoints. HTTP redirects return
    /// [`Error::Http`] so that a POST cannot be replayed at a different node.
    /// See [`HttpConfig::with_publish_connection_reuse`] for synchronous storage callbacks.
    pub fn new(config: HttpConfig) -> Result<Self> {
        config.validate()?;
        let scheme = if config.tls_enabled() {
            "https"
        } else {
            "http"
        };
        let mut endpoints = Vec::with_capacity(config.endpoints().endpoints().len());
        for endpoint in config.endpoints().endpoints() {
            let url = reqwest::Url::parse(&format!("{scheme}://{}", endpoint.authority()))
                .map_err(|_| Error::Config("invalid HTTP endpoint".into()))?;
            // URL parsers expand numeric spellings such as 127.1 and octal
            // IPv4 components. Reject aliases before sending any credentials.
            // IPv6 was parsed as a literal by Endpoint and may be compressed.
            if !endpoint.host().contains(':')
                && !url
                    .host_str()
                    .is_some_and(|host| host.eq_ignore_ascii_case(endpoint.host()))
            {
                return Err(Error::Config("ambiguous HTTP endpoint host".into()));
            }
            endpoints.push(url);
        }
        let selector = LoadBalanceSelector::new(config.endpoints().clone(), config.load_balance());
        // Runtime 1.12 can answer a control POST twice. Never put that socket
        // back into a pool, even for another command of the same kind.
        let control = Self::build_client(&config, 0)?;
        let publish = if config.publish_connection_reuse() {
            Self::build_client(&config, DEFAULT_POOL_SIZE)?
        } else {
            control.clone()
        };

        Ok(Self {
            inner: Arc::new(Inner {
                publish,
                control,
                config,
                selector,
                endpoints: endpoints.into_boxed_slice(),
            }),
        })
    }

    fn build_client(config: &HttpConfig, max_idle_per_host: usize) -> Result<Client> {
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(max_idle_per_host)
            .pool_idle_timeout(Some(Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS)))
            .tcp_nodelay(true);

        // EventMesh nodes are explicit SDK endpoints. Default to the Java
        // SDK's direct connection behavior, while allowing applications to
        // opt into reqwest's HTTP_PROXY/HTTPS_PROXY/NO_PROXY handling.
        if !config.proxy_from_env() {
            builder = builder.no_proxy();
        }

        if config.tls_enabled() {
            builder = builder.https_only(true);
        }

        builder
            .build()
            .map_err(|e| Error::Config(format!("reqwest client build error: {e}")))
    }

    pub(super) fn select_endpoint(&self) -> &reqwest::Url {
        &self.inner.endpoints[self.inner.selector.select()]
    }

    pub(super) async fn post_publish(
        &self,
        body: &[(String, String)],
        headers: &[(&str, String)],
    ) -> Result<String> {
        self.post_form(
            &self.inner.publish,
            self.select_endpoint(),
            uri::ROOT,
            body,
            headers,
        )
        .await
        .map_err(RequestFailure::into_error)
    }

    pub(super) async fn post_control(
        &self,
        endpoint: &reqwest::Url,
        path: &str,
        body: &[(String, String)],
        headers: &[(&str, String)],
    ) -> std::result::Result<String, RequestFailure> {
        self.post_form(&self.inner.control, endpoint, path, body, headers)
            .await
    }

    async fn post_form(
        &self,
        client: &Client,
        endpoint: &reqwest::Url,
        path: &str,
        body: &[(String, String)],
        headers: &[(&str, String)],
    ) -> std::result::Result<String, RequestFailure> {
        let timeout = self.config().request_timeout();
        let mut url = endpoint.clone();
        url.set_path(path);
        tracing::debug!("HTTP POST {} (timeout={:?})", url, timeout);

        let mut req = client.post(url).form(body).timeout(timeout);
        for (k, v) in headers {
            req = req.header(*k, v);
        }

        let resp = req.send().await.map_err(|e| {
            let unsent = e.is_builder() || e.is_connect();
            let error = if e.is_timeout() {
                Error::Timeout(timeout)
            } else {
                Error::HttpTransport(Box::new(e))
            };
            if unsent {
                RequestFailure::Unchanged(error)
            } else {
                RequestFailure::Unconfirmed(error)
            }
        })?;

        let success = resp.status().is_success();
        let status = resp.status().as_u16();
        // Some peers omit the command echo. A conflicting echo leaves the
        // outcome unknown, even when the body claims success or rejection.
        let echoed = resp.headers().get_all("code");
        if let Some((_, expected)) = headers.iter().find(|(key, _)| *key == "code") {
            if success && echoed.iter().any(|code| code != expected.as_str()) {
                return Err(RequestFailure::Unconfirmed(Error::Protocol {
                    transport: "http",
                    message: format!("response code header does not match command {expected}"),
                }));
            }
        }
        let text = resp.text().await.map_err(|e| {
            // Once a rejection is known, its status determines heartbeat retries
            // even when reading the diagnostic body takes too long.
            RequestFailure::Unconfirmed(if success && e.is_timeout() {
                Error::Timeout(timeout)
            } else {
                Error::Http {
                    status,
                    message: format!("failed to read response body: {e}"),
                    source: Some(Box::new(e)),
                }
            })
        })?;

        if !success {
            return Err(RequestFailure::Unconfirmed(Error::Http {
                status,
                message: text,
                source: None,
            }));
        }

        Ok(text)
    }

    /// Validated public configuration shared by every role.
    pub(crate) fn config(&self) -> &HttpConfig {
        &self.inner.config
    }
}

#[cfg(all(test, feature = "http-server"))]
mod tests;
