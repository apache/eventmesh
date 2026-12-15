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

/// Adapt an asynchronous notification callback for a managed webhook.
///
/// Requires `http-server`. Pass the result to [`crate::HttpClient::consumer`] or
/// [`WebhookServer::bind`]. A successful callback acknowledges the message.
/// Returning an error requests redelivery from the Runtime. Webhooks have no
/// reply channel, so the callback returns [`crate::Result<()>`].
///
/// ```
/// use eventmesh::webhook::notification_handler;
///
/// let handler = notification_handler(|message| async move {
///     println!("received {:?}", message.kind());
///     Ok(())
/// });
/// ```
#[cfg(feature = "http-server")]
pub fn notification_handler<F, Fut>(callback: F) -> impl crate::MessageHandler
where
    F: Fn(crate::Message) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = crate::Result<()>> + Send + 'static,
{
    move |message| {
        let result = callback(message);
        async move { result.await.map(|()| None) }
    }
}

#[cfg(feature = "http-server")]
pub(crate) const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Network settings for an SDK-managed HTTP webhook consumer.
#[cfg(feature = "http-server")]
#[derive(Debug, Clone)]
pub struct WebhookOptions {
    bind_addr: std::net::SocketAddr,
    advertise_url: Option<String>,
    pub(crate) max_body_bytes: usize,
}

#[cfg(feature = "http-server")]
impl WebhookOptions {
    /// Listen on `bind_addr` and derive the callback URL from the bound address.
    pub fn new(bind_addr: std::net::SocketAddr) -> Self {
        Self {
            bind_addr,
            advertise_url: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    /// Override the URL registered with EventMesh.
    ///
    /// This is normally required when binding to `0.0.0.0` or when EventMesh
    /// runs in a container or on another host.
    pub fn with_advertise_url(mut self, url: impl Into<String>) -> Self {
        self.advertise_url = Some(url.into());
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

    pub(crate) fn advertise_url(&self) -> Option<&str> {
        self.advertise_url.as_deref()
    }

    pub(crate) fn validate(&self) -> crate::Result<()> {
        if let Some(url) = self.advertise_url() {
            validate_webhook_url(url)?;
        } else if self.bind_addr.ip().is_unspecified() {
            return Err(crate::Error::Config(
                "an advertise URL is required when the webhook binds to an unspecified address"
                    .into(),
            ));
        }
        Ok(())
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
    if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.authority().is_none() {
        return Err(crate::Error::InvalidArgument(
            "webhook URL must be an absolute http:// or https:// URL".into(),
        ));
    }
    if matches!(uri.host(), Some("0.0.0.0" | "::" | "[::]")) {
        return Err(crate::Error::InvalidArgument(
            "webhook URL must use an address reachable by EventMesh".into(),
        ));
    }
    Ok(())
}

/// Built-in axum webhook server.
#[cfg(feature = "http-server")]
pub use crate::transport::http::WebhookServer;

#[cfg(all(test, feature = "http-server"))]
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
    fn unspecified_bind_address_requires_an_advertise_url() {
        let options = WebhookOptions::new("0.0.0.0:8080".parse().unwrap());
        assert!(options.validate().is_err());
        assert!(options
            .with_advertise_url("http://127.0.0.1:8080/eventmesh/callback")
            .validate()
            .is_ok());
    }
}
