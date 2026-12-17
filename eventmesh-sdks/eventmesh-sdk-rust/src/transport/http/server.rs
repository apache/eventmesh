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
use crate::transport::http::consumer::CallbackSubscription;
use crate::transport::http::webhook::{WebhookHandler, WebhookState};
use crate::webhook::{NotificationHandler, WebhookOptions};

/// A built-in axum-based webhook server.
///
/// Bind with [`WebhookServer::bind`], optionally call
/// [`WebhookServer::with_graceful_shutdown`], then `.await` to run.
///
/// Dropping the serving future signals cancellation of pending handlers and
/// prevents further dispatch on existing connections. Callbacks request
/// redelivery where the connection allows it. To let active handlers finish,
/// trigger the graceful shutdown signal and keep awaiting the server.
///
/// The server binds to `addr`, but the URL registered with the EventMesh
/// runtime (via [`WebhookServer::url`]) must be reachable *from the runtime's
/// perspective*. If the runtime runs in Docker and the consumer on the host,
/// `0.0.0.0` is not a valid target — use [`WebhookServer::with_advertise_url`]
/// to set a URL the runtime can actually POST to.
///
/// # Keeping the registration after a failed subscription
///
/// Keep the [`WebhookRegistration`](crate::http::WebhookRegistration)
/// outside the subscription future. If the request fails or is cancelled,
/// the same handle can unregister the original batch on the selected node.
///
/// Use a dedicated URL for each registration. A standalone server passes only
/// the decoded [`Message`](crate::Message) to the handler. For CloudEvents,
/// the outer form's topic and delivery group are unavailable there. A group
/// inside the event may refer to an earlier delivery. For automatic checks
/// use [`HttpClient::consumer`](crate::http::HttpClient::consumer). To check
/// the form yourself, host an endpoint and inspect the fields returned by
/// [`parse_push_body`](crate::http::codec::parse_push_body) before conversion.
///
/// ```no_run
/// use std::future::{Future, IntoFuture};
/// use std::net::SocketAddr;
/// use eventmesh::{
///     combine_cleanup_results, webhook::WebhookServer, HttpClient,
///     NotificationHandler, Result, Subscription,
/// };
///
/// async fn serve(
///     client: &HttpClient,
///     addr: SocketAddr,
///     handler: impl NotificationHandler,
///     stop: impl Future<Output = ()>,
/// ) -> Result<()> {
///     let (shutdown, stopped) = tokio::sync::oneshot::channel();
///     let server = WebhookServer::bind(addr, handler).await?
///         .with_graceful_shutdown(async { let _ = stopped.await; });
///     let registration = client.webhook_registration("orders-worker", server.url())?;
///     let mut serving = server.into_future();
///     let result = tokio::select! {
///         result = &mut serving => {
///             return combine_cleanup_results(result, registration.close().await);
///         }
///         _ = stop => Ok(()),
///         result = async {
///             registration.subscribe_all([Subscription::new("orders")]).await?;
///             registration.join().await
///         } => result,
///     };
///     let unregister = async {
///         let cleanup = registration.close().await;
///         // Retry failed removal here while you still own the group.
///         let _ = shutdown.send(());
///         combine_cleanup_results(result, cleanup)
///     };
///     let (result, drained) = tokio::join!(unregister, serving);
///     combine_cleanup_results(result, drained)
/// }
/// ```
#[must_use = "the bound webhook server must be awaited to serve callbacks"]
pub struct WebhookServer {
    callback: MethodRouter,
    abort_handlers: CancellationToken,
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
        subscription: Option<CallbackSubscription>,
    ) -> Result<Self>
    where
        H: NotificationHandler,
    {
        let listener = tokio::net::TcpListener::bind(options.bind_addr()).await?;
        let addr = listener.local_addr()?;
        let callback = post(WebhookHandler::handle).with_state(Arc::new(WebhookState::new(
            handler,
            abort_handlers.clone(),
            subscription,
        )));
        Ok(Self {
            callback,
            abort_handlers,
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
    /// stops accepting new connections and drains active ones. This includes
    /// requests still reading the body. The server sets no drain deadline.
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
        // Axum dispatches callbacks on separate connection tasks. Keep the
        // guard through graceful drain so only cancellation interrupts them.
        let _abort = self.abort_handlers.drop_guard();
        let serve = axum::serve(self.listener, router);
        let result = if let Some(signal) = self.shutdown {
            // Axum also spawns its signal future. Tie that task to this
            // listener even if the application signal never resolves.
            let (_serving, dropped) = tokio::sync::oneshot::channel::<()>();
            serve
                .with_graceful_shutdown(async move {
                    tokio::select! {
                        () = signal => {}
                        _ = dropped => {}
                    }
                })
                .await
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

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;

    use super::*;

    const LIMIT: Duration = Duration::from_secs(3);

    #[tokio::test]
    async fn aborting_standalone_server_stops_keep_alive_and_releases_shutdown_signal() {
        let calls = Arc::new(AtomicUsize::new(0));
        let invoked = calls.clone();
        let (signal, dropped) = oneshot::channel::<()>();
        let server = WebhookServer::bind("127.0.0.1:0".parse().unwrap(), move |_| {
            invoked.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        })
        .await
        .unwrap()
        .with_graceful_shutdown(async move {
            let _alive = signal;
            pending().await
        });
        let url = server.url();
        let task = tokio::spawn(server.into_future());
        let http = reqwest::Client::builder()
            .no_proxy()
            .http1_only()
            .timeout(LIMIT)
            .build()
            .unwrap();
        let push = || http.post(&url).body("topic=orders&content=x").send();
        let reply: serde_json::Value = push().await.unwrap().json().await.unwrap();
        assert_eq!(reply["retCode"], 1);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        // An existing connection can race graceful shutdown. It may return
        // RETRY or close, but it must never dispatch another callback.
        if let Ok(response) = push().await {
            let reply: serde_json::Value = response.json().await.unwrap();
            assert_eq!(reply["retCode"], 2);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        timeout(LIMIT, dropped)
            .await
            .expect("shutdown signal remained alive after cancellation")
            .unwrap_err();
    }

    #[tokio::test]
    async fn aborting_standalone_server_cancels_inflight_handler_without_shutdown_signal() {
        let (entered, mut running) = mpsc::unbounded_channel();
        let server = WebhookServer::bind("127.0.0.1:0".parse().unwrap(), move |_| {
            let entered = entered.clone();
            async move {
                let (_alive, dropped) = oneshot::channel::<()>();
                entered.send(dropped).unwrap();
                pending().await
            }
        })
        .await
        .unwrap();
        let url = server.url();
        let task = tokio::spawn(server.into_future());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let push = tokio::spawn(http.post(url).body("topic=orders&content=x").send());
        let dropped = timeout(LIMIT, running.recv()).await.unwrap().unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        timeout(LIMIT, dropped)
            .await
            .expect("in-flight handler remained alive after cancellation")
            .unwrap_err();
        let response = timeout(LIMIT, push).await.unwrap().unwrap().unwrap();
        let reply: serde_json::Value = response.json().await.unwrap();
        assert_eq!(reply["retCode"], 2);
    }
}
