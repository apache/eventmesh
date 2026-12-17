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

//! HTTP client API (`http-client`, also included by `http`).
//!
//! Producers, external webhook registration, and codec helpers are independent
//! of a server framework. `http-server` adds the SDK-managed axum consumer.

/// Framework-independent helpers for custom webhook endpoints.
pub mod codec {
    pub use crate::transport::http::codec::{
        parse_push_body, PushMessageRequestBody, WebhookReply,
    };
}

#[cfg(feature = "http-server")]
use crate::combine_cleanup_results;
use crate::error::{Error, Result};
#[cfg(feature = "http-server")]
use crate::subscription::Subscription;
#[cfg(feature = "http-server")]
use crate::transport::http::{consumer::CallbackSubscription, WebhookServer};
pub use crate::transport::http::{HttpClient, HttpProducer, WebhookRegistration};
#[cfg(feature = "http-server")]
use crate::transport::task::BackgroundTask;
#[cfg(feature = "http-server")]
use crate::webhook::{NotificationHandler, WebhookOptions};
#[cfg(feature = "http-server")]
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

fn prepare_consumer(group: &str) -> Result<tokio::runtime::Handle> {
    crate::config::validate_group("consumer", group)?;
    tokio::runtime::Handle::try_current().map_err(|_| {
        Error::Config("HTTP consumer construction requires an active Tokio runtime".into())
    })
}

impl HttpClient {
    /// Create a publishing role for the given producer group.
    pub fn producer(&self, group: impl Into<String>) -> Result<HttpProducer> {
        HttpProducer::new(self.clone(), group.into())
    }

    /// Start an SDK-managed HTTP consumer.
    ///
    /// The callback socket is bound before subscriptions are registered. The
    /// returned consumer owns the axum server, one Runtime registration, and
    /// heartbeat task as one lifecycle.
    /// Requires the `http-server` feature (also included by `http`).
    /// Pass a [`NotificationHandler`] or an async callback returning `Result<()>`.
    /// An error requests redelivery. Webhooks cannot deliver a business reply.
    ///
    /// Register all topics for this group together. Runtime can stop delivering
    /// to the group if it receives a second registration on the same node.
    /// Use a dedicated consumer group per handle. The managed server accepts
    /// deliveries for those topics while registration is in progress. It
    /// requests redelivery without invoking the handler for other topics or
    /// when the form's `extFields.rsp0group` names a different consumer group.
    /// Callbacks without this field still use the topic check.
    ///
    /// If registration fails, the SDK cancels pending callbacks and requests
    /// redelivery where the connection remains available. If the registration
    /// may have taken effect, startup also attempts to unregister before
    /// returning. A second failure is reported through [`Error::Cleanup`]
    /// without a consumer handle. To retain control of cleanup retries,
    /// bind a [`WebhookServer`](crate::webhook::WebhookServer) separately
    /// and keep the handle from [`Self::webhook_registration`].
    /// Startup cleanup waits for active connections, including requests
    /// still reading the body, with no SDK deadline on that wait.
    /// Cancelling startup stops local tasks only.
    /// A registration already accepted by the runtime is not rolled back by
    /// cancellation.
    #[cfg(feature = "http-server")]
    pub async fn consumer<H>(
        &self,
        group: impl Into<String>,
        webhook: WebhookOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<HttpConsumer>
    where
        H: NotificationHandler,
    {
        let path = webhook.managed_route()?;
        let group = group.into();
        let runtime = prepare_consumer(&group)?;
        let subscriptions: Vec<_> = subscriptions.into_iter().collect();
        let lifecycle = CancellationToken::new();
        // Binding resolves an ephemeral port before we fix the callback URL.
        let (topics, receiver) = tokio::sync::watch::channel(Default::default());
        let abort_handlers = CancellationToken::new();
        let server = WebhookServer::bind_with_abort(
            webhook,
            handler,
            abort_handlers.clone(),
            Some(CallbackSubscription {
                group: group.clone(),
                topics: receiver,
            }),
        )
        .await?;
        let mut registration = WebhookRegistration::new(
            self.clone(),
            group,
            server.url(),
            lifecycle.clone(),
            &runtime,
        )?;
        registration.callback_topics = Some(topics);
        let server = server.with_graceful_shutdown(lifecycle.clone().cancelled_owned());

        // Stop heartbeats on every server exit, including panic and cancellation.
        let stop_on_exit = lifecycle.clone().drop_guard();
        let server_handle = runtime.spawn(async move {
            let _guard = stop_on_exit;
            server.serve(&path).await
        });
        // Own the tasks before the next await so cancellation during startup
        // runs the same Drop cleanup as a fully constructed consumer.
        let consumer = HttpConsumer {
            registration,
            lifecycle,
            abort_handlers,
            server_handle: Mutex::new(BackgroundTask::new(server_handle)),
        };

        if let Err(error) = consumer.subscribe_all(subscriptions).await {
            // Early callbacks may depend on the caller finishing startup.
            // Cancel them before close waits for the server to drain.
            consumer.abort_handlers.cancel();
            return combine_cleanup_results(Err(error), consumer.close().await);
        }

        let server_finished = consumer.server_handle.lock().await.is_finished();
        if server_finished {
            consumer.close().await?;
            return Err(Error::ChannelClosed(
                "HTTP webhook server stopped during consumer startup".into(),
            ));
        }

        Ok(consumer)
    }

    /// Manage one application-owned HTTP(S) callback. Use an absolute URL
    /// reachable by Runtime. Invalid URLs return [`crate::Error::InvalidArgument`].
    ///
    /// The first [`WebhookRegistration::subscribe_all`] selects a Runtime node
    /// for the lifetime of this handle. To choose the node explicitly, create
    /// the client with a single [`crate::config::Endpoint`]. Publishing still
    /// uses the client's load balancer.
    pub fn webhook_registration(
        &self,
        group: impl Into<String>,
        webhook_url: impl Into<String>,
    ) -> Result<WebhookRegistration> {
        let group = group.into();
        let runtime = prepare_consumer(&group)?;
        WebhookRegistration::new(
            self.clone(),
            group,
            webhook_url.into(),
            CancellationToken::new(),
            &runtime,
        )
    }
}

/// An SDK-managed HTTP consumer with an embedded axum callback server.
///
/// [`Self::close`] drains running callbacks. Dropping the consumer cancels
/// pending handler futures and requests redelivery where the connection
/// remains available. It cannot undo side effects or stop detached work.
#[cfg(feature = "http-server")]
#[must_use = "dropping the consumer stops the callback server and heartbeats without unregistering"]
pub struct HttpConsumer {
    registration: WebhookRegistration,
    lifecycle: CancellationToken,
    abort_handlers: CancellationToken,
    server_handle: Mutex<BackgroundTask<Result<()>>>,
}

#[cfg(feature = "http-server")]
impl HttpConsumer {
    /// Register a complete set of topics on the running callback server.
    ///
    /// The initial batch is registered by [`HttpClient::consumer`]. Repeating
    /// a confirmed batch succeeds locally. A different set of topics or
    /// modes returns [`Error::Unsupported`] until [`Self::unsubscribe_all`]
    /// succeeds. These two operations are independent and can leave a gap
    /// in delivery.
    /// Use [`Self::resubscribe`] to recover a lost registration.
    pub async fn subscribe_all(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
    ) -> Result<()> {
        self.registration.subscribe_all(subscriptions).await
    }

    /// Restore all topics on the original Runtime node without restarting
    /// the callback server. Only call this after confirming the Runtime lost
    /// the registration. Repeating a healthy registration can stop delivery
    /// for the group. See [`WebhookRegistration::resubscribe`] for retry and
    /// cleanup behavior.
    pub async fn resubscribe(&self) -> Result<()> {
        self.registration.resubscribe().await
    }

    /// Remove all topics while keeping the callback server running.
    ///
    /// After success, late deliveries request a retry without entering the
    /// handler. Already running handlers may finish. Call [`Self::subscribe_all`]
    /// to register another batch. If no batch is registered this returns
    /// [`Error::InvalidArgument`]. Use [`Self::close`] to stop the server too.
    pub async fn unsubscribe_all(&self) -> Result<()> {
        self.registration.unsubscribe_all().await
    }

    /// Return the URL registered with EventMesh.
    pub fn webhook_url(&self) -> &str {
        self.registration.webhook_url()
    }

    /// Signal heartbeat and callback serving to stop.
    pub fn shutdown(&self) {
        self.lifecycle.cancel();
    }

    /// Wait until the callback server exits and report background task failure.
    ///
    /// A permanent heartbeat rejection stops the server and reports the
    /// original error here. Call [`Self::close`] to unregister remotely.
    ///
    /// Only the first completed `join()`, including the one inside [`Self::close`],
    /// receives the task results. Other concurrent or later `join()` calls return
    /// `Ok(())` even if the server or heartbeat failed.
    /// Cancelling this wait preserves task ownership and pending results. Call
    /// `join()` again to finish waiting, or drop the consumer to abort its tasks.
    pub async fn join(&self) -> Result<()> {
        let mut server = self.server_handle.lock().await;
        server.wait().await;
        let heartbeat_result = self.registration.join().await;
        let server_result = match server.take_result() {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(server_join_error(error)),
            None => Ok(()),
        };
        combine_cleanup_results(server_result, heartbeat_result)
    }

    /// Drain a submitted heartbeat, stop scheduling, unregister, and join.
    ///
    /// Subscription changes are rejected once closing begins. Failed remote
    /// unregisters remain tracked and can be retried by calling `close` again.
    ///
    /// This calls [`Self::join`] and reports any server or heartbeat failure still
    /// pending. Cancelling the wait leaves the task results available. After a
    /// completed join, `close()` reports only the outcome of this cleanup attempt.
    pub async fn close(&self) -> Result<()> {
        let unregister_result = self.registration.stop_and_unregister().await;
        self.shutdown();
        let join_result = self.join().await;
        combine_cleanup_results(unregister_result, join_result)
    }
}

#[cfg(feature = "http-server")]
impl Drop for HttpConsumer {
    fn drop(&mut self) {
        // Axum runs each connection in its own task. Aborting the listener
        // alone would leave in-flight callbacks running after the owner drops.
        self.abort_handlers.cancel();
        self.shutdown();
    }
}

#[cfg(feature = "http-server")]
fn server_join_error(error: tokio::task::JoinError) -> Error {
    Error::Protocol {
        transport: "http",
        message: format!("webhook server task failed: {error}"),
    }
}

#[cfg(all(test, feature = "http-server"))]
mod tests;
