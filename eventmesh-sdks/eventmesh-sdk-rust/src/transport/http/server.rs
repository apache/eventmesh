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

//! Built-in webhook server (axum).
//!
//! Receives EventMesh pushes and dispatches them to [`NotificationHandler`]. The
//! public [`crate::http::HttpClient::consumer`] API manages this server with
//! its subscriptions, or applications can bind [`crate::webhook::WebhookServer`]
//! separately. See `examples/http/consumer_server.rs` for the managed lifecycle.

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use axum::{
    extract::DefaultBodyLimit,
    routing::{post, MethodRouter},
    Router,
};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::error::{Error, Result};
use crate::transport::http::consumer::CallbackTopics;
use crate::transport::http::webhook::{WebhookHandler, WebhookState};
use crate::webhook::{NotificationHandler, WebhookOptions};

/// A built-in axum-based webhook server.
///
/// Bind with [`WebhookServer::bind`], optionally call
/// [`WebhookServer::with_graceful_shutdown`], then `.await` to run.
///
/// The server binds to `addr`, but the URL registered with the EventMesh
/// runtime (via [`WebhookServer::url`]) must be reachable *from the runtime's
/// perspective*. If the runtime runs in Docker and the consumer on the host,
/// `0.0.0.0` is not a valid target — use [`WebhookServer::with_advertise_url`]
/// to set a URL the runtime can actually POST to.
#[must_use = "the bound webhook server must be awaited to serve callbacks"]
pub struct WebhookServer {
    callback: MethodRouter,
    addr: SocketAddr,
    listener: tokio::net::TcpListener,
    options: WebhookOptions,
    shutdown: Option<Pin<Box<dyn Future<Output = ()> + Send + 'static>>>,
}

impl WebhookServer {
    /// Bind `addr` before returning, so callers can safely register the webhook
    /// URL without a connection-refused window.
    ///
    /// Webhooks only acknowledge deliveries. A handler returning a business
    /// reply cannot be bound to a webhook server.
    ///
    /// ```compile_fail
    /// use eventmesh::{webhook::WebhookServer, Message};
    ///
    /// # async fn bind(addr: std::net::SocketAddr) {
    /// let _ = WebhookServer::bind(addr, |message: Message| async move {
    ///     Ok(Some(message))
    /// }).await;
    /// # }
    /// ```
    pub async fn bind<H>(addr: SocketAddr, handler: H) -> Result<Self>
    where
        H: NotificationHandler,
    {
        Self::bind_with_abort(
            WebhookOptions::new(addr),
            handler,
            CancellationToken::new(),
            None,
        )
        .await
    }

    pub(crate) async fn bind_with_abort<H>(
        options: WebhookOptions,
        handler: H,
        abort_handlers: CancellationToken,
        topics: Option<CallbackTopics>,
    ) -> Result<Self>
    where
        H: NotificationHandler,
    {
        let listener = tokio::net::TcpListener::bind(options.bind_addr()).await?;
        let addr = listener.local_addr()?;
        let callback = post(WebhookHandler::handle).with_state(Arc::new(WebhookState::new(
            handler,
            abort_handlers,
            topics,
        )));
        Ok(Self {
            callback,
            addr,
            listener,
            options,
            shutdown: None,
        })
    }

    /// The full webhook URL that should be registered with the EventMesh runtime.
    ///
    /// Returns the [`with_advertise_url`](Self::with_advertise_url) value if set;
    /// otherwise derives `http://{addr}{path}` from the bind address. Note that
    /// when bound to `0.0.0.0` the derived URL is unreachable from another host
    /// (or a Docker container) — use `with_advertise_url` in those cases.
    pub fn url(&self) -> String {
        self.options.url(self.addr)
    }

    /// Override the webhook URL returned by [`url`](Self::url).
    ///
    /// Use this when the bind address is not reachable from the EventMesh
    /// runtime (e.g. bound to `0.0.0.0`, or the runtime is in a Docker
    /// container). Example: `http://127.0.0.1:9090/eventmesh/callback`.
    /// The advertised path also selects the route unless [`Self::with_local_path`] is set.
    pub fn with_advertise_url(mut self, url: impl Into<String>) -> Self {
        self.options = self.options.with_advertise_url(url);
        self
    }

    /// Set the literal local route when a proxy rewrites the advertised path.
    /// Invalid paths cause the server future to return a configuration error.
    pub fn with_local_path(mut self, path: impl Into<String>) -> Self {
        self.options = self.options.with_local_path(path);
        self
    }

    /// Limit the complete form-encoded callback body in bytes (default 2 MiB).
    /// Larger requests receive HTTP 413 before the handler runs. For a managed
    /// consumer, use [`crate::webhook::WebhookOptions::with_max_body_bytes`].
    pub fn with_max_body_bytes(mut self, bytes: usize) -> Self {
        self.options = self.options.with_max_body_bytes(bytes);
        self
    }

    /// Attach a graceful shutdown signal. When `signal` resolves, the server
    /// stops accepting new connections and drains active ones.
    pub fn with_graceful_shutdown(
        mut self,
        signal: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        self.shutdown = Some(Box::pin(signal));
        self
    }

    /// Serve the literal path validated by WebhookOptions.
    pub(crate) async fn serve(self, path: &str) -> Result<()> {
        info!("webhook server listening on http://{}", self.addr);
        let router = Router::new()
            .route(path, self.callback)
            .layer(DefaultBodyLimit::max(self.options.max_body_bytes));
        let serve = axum::serve(self.listener, router);
        let result = if let Some(signal) = self.shutdown {
            serve.with_graceful_shutdown(signal).await
        } else {
            serve.await
        };
        result.map_err(|e| Error::Protocol {
            transport: "http",
            message: format!("webhook server error: {e}"),
        })
    }
}

impl IntoFuture for WebhookServer {
    type Output = Result<()>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            // Standalone builders can still change the path after binding.
            let path = self.options.route()?;
            self.serve(&path).await
        })
    }
}
