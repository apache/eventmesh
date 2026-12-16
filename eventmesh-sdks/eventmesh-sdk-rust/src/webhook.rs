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

//! Semantic HTTP webhook acknowledgement helpers.

#[cfg(feature = "http-server")]
pub use crate::{notification_handler, NotificationHandler};

#[cfg(feature = "http-server")]
const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

#[cfg(feature = "http-server")]
const DEFAULT_WEBHOOK_PATH: &str = "/eventmesh/callback";

/// Network settings for an SDK-managed HTTP webhook consumer.
#[cfg(feature = "http-server")]
#[derive(Debug, Clone)]
pub struct WebhookOptions {
    bind_addr: std::net::SocketAddr,
    advertise_url: Option<String>,
    local_path: Option<String>,
    pub(crate) max_body_bytes: usize,
}

#[cfg(feature = "http-server")]
impl WebhookOptions {
    /// Listen on `bind_addr` and derive the callback URL from the bound address.
    pub fn new(bind_addr: std::net::SocketAddr) -> Self {
        Self {
            bind_addr,
            advertise_url: None,
            local_path: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    /// Override the URL registered with EventMesh.
    ///
    /// This is normally required when binding to `0.0.0.0` or when EventMesh
    /// runs in a container or on another host. Use an absolute HTTP(S) URL
    /// with a reachable host and an optional port in `1..=65535`.
    /// The server listens on the advertised path unless you override it
    /// with [`Self::with_local_path`] for a rewriting proxy.
    pub fn with_advertise_url(mut self, url: impl Into<String>) -> Self {
        self.advertise_url = Some(url.into());
        self
    }

    /// Listen on this literal path (for example `/internal/orders`).
    /// Without an advertised URL, the SDK registers this path on the bound
    /// address. The default without either option is `/eventmesh/callback`.
    pub fn with_local_path(mut self, path: impl Into<String>) -> Self {
        self.local_path = Some(path.into());
        self
    }

    /// Limit the complete form-encoded callback body in bytes (default 2 MiB).
    /// Include metadata and percent-encoding overhead when sizing this limit.
    /// Larger requests receive HTTP 413 before the handler runs.
    pub fn with_max_body_bytes(mut self, bytes: usize) -> Self {
        self.max_body_bytes = bytes;
        self
    }

    pub(crate) const fn bind_addr(&self) -> std::net::SocketAddr {
        self.bind_addr
    }

    pub(crate) fn url(&self, addr: std::net::SocketAddr) -> String {
        self.advertise_url.clone().unwrap_or_else(|| {
            let path = self.local_path.as_deref().unwrap_or(DEFAULT_WEBHOOK_PATH);
            format!("http://{addr}{path}")
        })
    }

    pub(crate) fn route(&self) -> crate::Result<String> {
        let path = match (&self.local_path, &self.advertise_url) {
            (Some(path), _) => path.clone(),
            (None, Some(url)) => url
                .parse::<http::Uri>()
                .map_err(|_| crate::Error::Config("invalid advertised webhook URL".into()))?
                .path()
                .to_owned(),
            (None, None) => DEFAULT_WEBHOOK_PATH.to_owned(),
        };
        // The callback is one literal route. Never pass patterns or invalid
        // paths to axum, which can panic during route construction.
        if !path.starts_with('/')
            || path.contains(['?', '#', '{', '}'])
            || path.parse::<http::uri::PathAndQuery>().is_err()
            || path
                .split('/')
                .any(|segment| segment.starts_with([':', '*']))
        {
            return Err(crate::Error::Config(
                "webhook requires a literal absolute path".into(),
            ));
        }
        Ok(path)
    }

    // Managed servers know their final local route before binding. The shared
    // registration path checks the final URL once the bound port is known.
    pub(crate) fn managed_route(&self) -> crate::Result<String> {
        if self.advertise_url.is_none() && self.bind_addr.ip().is_unspecified() {
            return Err(crate::Error::Config(
                "an advertise URL is required when the webhook binds to an unspecified address"
                    .into(),
            ));
        }
        self.route()
    }
}

/// Both registration transports deliver through the same asynchronous HTTP
/// callback. Validate the whole batch before registering any of its topics.
#[cfg(any(feature = "grpc", feature = "http-client"))]
pub(crate) fn validate_registration(items: &[crate::Subscription], url: &str) -> crate::Result<()> {
    if items.is_empty() {
        return Err(crate::Error::InvalidArgument(
            "subscription items must not be empty".into(),
        ));
    }
    for item in items {
        item.validate()?;
        if item.delivery_type == crate::DeliveryType::Sync {
            return Err(crate::Error::Unsupported(
                "webhooks cannot deliver request/reply responses; use a gRPC stream or TCP".into(),
            ));
        }
    }
    validate_webhook_url(url)
}

#[cfg(any(feature = "grpc", feature = "http-client"))]
pub(crate) fn validate_webhook_url(url: &str) -> crate::Result<()> {
    let uri = url
        .parse::<http::Uri>()
        .map_err(|error| crate::Error::InvalidArgument(format!("invalid webhook URL: {error}")))?;
    let (Some("http" | "https"), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return Err(crate::Error::InvalidArgument(
            "webhook URL must be an absolute http:// or https:// URL".into(),
        ));
    };
    let host = authority.host();
    if host.is_empty() {
        return Err(crate::Error::InvalidArgument(
            "webhook URL must contain a host".into(),
        ));
    }
    let unspecified = match host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        Some(literal) => literal
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| crate::Error::InvalidArgument("invalid webhook IPv6 address".into()))?
            .is_unspecified(),
        None => host == "0.0.0.0",
    };
    if unspecified {
        return Err(crate::Error::InvalidArgument(
            "webhook URL must use an address reachable by EventMesh".into(),
        ));
    }
    // Authority::port_u16() returns None for both a missing port and a
    // malformed one. Check the suffix after the host, including IPv6 brackets.
    let host_port = authority.as_str().rsplit('@').next().unwrap_or_default();
    if host_port != host {
        let port = host_port
            .strip_prefix(host)
            .and_then(|suffix| suffix.strip_prefix(':'))
            .filter(|port| port.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|port| port.parse::<u16>().ok());
        if !matches!(port, Some(1..)) {
            return Err(crate::Error::InvalidArgument(
                "webhook URL port must be a number in 1..=65535".into(),
            ));
        }
    }
    Ok(())
}

/// Built-in axum webhook server.
#[cfg(feature = "http-server")]
pub use crate::transport::http::WebhookServer;

#[cfg(all(test, any(feature = "grpc", feature = "http-client")))]
mod tests {
    use super::*;

    #[test]
    fn webhook_urls_must_be_absolute_http_urls() {
        assert!(validate_webhook_url("http://127.0.0.1:8080/callback").is_ok());
        assert!(validate_webhook_url("https://example.com/callback").is_ok());
        assert!(validate_webhook_url("/callback").is_err());
        assert!(validate_webhook_url("ftp://example.com/callback").is_err());
        assert!(validate_webhook_url("http://0.0.0.0:8080/callback").is_err());
        assert!(validate_webhook_url("http://[::]:8080/callback").is_err());
        assert!(validate_webhook_url(" ").is_err());
    }

    #[test]
    fn webhook_urls_require_a_host_and_a_valid_explicit_port() {
        for url in [
            "http://localhost/callback",
            "https://example.com:65535/callback",
            "http://127.0.0.1:1/callback",
            "https://[2001:db8::1]/callback",
            "http://[::1]:8080/callback",
        ] {
            assert!(validate_webhook_url(url).is_ok(), "{url}");
        }
        for url in [
            "http://:80/callback",
            "http://example.org:/callback",
            "http://example.org:bogus/callback",
            "http://example.org:+80/callback",
            "http://127.0.0.1:65536/callback",
            "http://example.org:0/callback",
            "http://[::1]:65536/callback",
            "http://[bad]:8080/callback",
            "http://[0:0:0:0:0:0:0:0]/callback",
        ] {
            assert!(
                matches!(
                    validate_webhook_url(url),
                    Err(crate::Error::InvalidArgument(_))
                ),
                "{url}"
            );
        }
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn local_path_is_literal_and_overrides_the_advertised_route() {
        let addr = "127.0.0.1:8080".parse().unwrap();
        for path in [
            "relative", "/{id}", "/:id", "/a/*path", "/a?b", "/a#b", "/a b",
        ] {
            assert!(
                WebhookOptions::new(addr)
                    .with_local_path(path)
                    .managed_route()
                    .is_err(),
                "{path}"
            );
        }
        let options = WebhookOptions::new(addr).with_local_path("/orders");
        assert_eq!(options.url(addr), "http://127.0.0.1:8080/orders");
        assert_eq!(options.route().unwrap(), "/orders");
    }

    #[cfg(feature = "http-server")]
    #[test]
    fn unspecified_bind_address_requires_an_advertise_url() {
        let options = WebhookOptions::new("0.0.0.0:8080".parse().unwrap());
        assert!(options.managed_route().is_err());
        assert!(options
            .with_advertise_url("http://127.0.0.1:8080/eventmesh/callback")
            .managed_route()
            .is_ok());
    }
}
