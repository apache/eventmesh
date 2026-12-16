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

use crate::config::{ConsumerOptions, ProducerOptions};
#[cfg(feature = "http-server")]
use crate::error::Error;
use crate::error::Result;
#[cfg(feature = "http-server")]
use crate::subscription::Subscription;
#[cfg(feature = "http-server")]
use crate::transport::http::WebhookServer;
pub use crate::transport::http::{HttpClient, HttpProducer, WebhookRegistration};
#[cfg(feature = "http-server")]
use crate::transport::task::{combine_cleanup_results, BackgroundTask};
#[cfg(feature = "http-server")]
use crate::webhook::{NotificationHandler, WebhookOptions};
#[cfg(feature = "http-server")]
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

impl HttpClient {
    /// Create a publishing role.
    pub fn producer(&self, options: ProducerOptions) -> Result<HttpProducer> {
        HttpProducer::new(self.clone(), options)
    }

    /// Start an SDK-managed HTTP consumer.
    ///
    /// The callback socket is bound before subscriptions are registered. The
    /// returned consumer owns the axum server, runtime registrations, and
    /// heartbeat task as one lifecycle.
    /// Requires the `http-server` feature (also included by `http`).
    /// Pass a [`NotificationHandler`] or an async callback returning `Result<()>`.
    /// [`crate::webhook::notification_handler`] helps infer the callback's
    /// argument type. An error requests redelivery. Webhooks cannot deliver a
    /// business reply.
    ///
    /// Register all topics for this group together. Runtime can stop delivering
    /// to the group if it receives a second registration on the same node.
    /// Use a dedicated consumer group per handle. The managed server accepts
    /// deliveries for those topics while registration is in progress, and
    /// requests redelivery for other topics without invoking the handler.
    ///
    /// If registration fails after a possible remote change, startup attempts
    /// to unregister before returning. A second failure is reported through
    /// [`Error::Cleanup`]. Cancelling startup stops local tasks only.
    /// A registration already accepted by the runtime is not rolled back by
    /// cancellation.
    #[cfg(feature = "http-server")]
    pub async fn consumer<H>(
        &self,
        options: ConsumerOptions,
        webhook: WebhookOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<HttpConsumer>
    where
        H: NotificationHandler,
    {
        let path = webhook.managed_route()?;
        let subscriptions: Vec<_> = subscriptions.into_iter().collect();
        let lifecycle = CancellationToken::new();
        let mut registration = WebhookRegistration::new(self.clone(), options, lifecycle.clone())?;
        let abort_handlers = CancellationToken::new();
        let server = WebhookServer::bind_with_abort(
            webhook,
            handler,
            abort_handlers.clone(),
            Some(registration.watch_topics()),
        )
        .await?;
        let webhook_url = server.url();
        let server = server.with_graceful_shutdown(lifecycle.clone().cancelled_owned());

        // Stop heartbeats on every server exit, including panic and cancellation.
        let stop_on_exit = lifecycle.clone().drop_guard();
        let server_handle = tokio::spawn(async move {
            let _guard = stop_on_exit;
            server.serve(&path).await
        });
        // Own the tasks before the next await so cancellation during startup
        // runs the same Drop cleanup as a fully constructed consumer.
        let consumer = HttpConsumer {
            registration,
            webhook_url,
            lifecycle,
            abort_handlers,
            server_handle: Mutex::new(BackgroundTask::new(server_handle)),
        };

        if let Err(error) = consumer
            .registration
            .subscribe_all(subscriptions, consumer.webhook_url.clone())
            .await
        {
            return Err(match consumer.close().await {
                Ok(()) => error,
                Err(cleanup) => Error::Cleanup {
                    operation: Box::new(error),
                    shutdown: Box::new(cleanup),
                },
            });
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

    /// Create a registration manager for an application-owned HTTP endpoint.
    /// Register multiple topics together with [`WebhookRegistration::subscribe_all`].
    pub fn webhook_registration(&self, options: ConsumerOptions) -> Result<WebhookRegistration> {
        WebhookRegistration::new(self.clone(), options, CancellationToken::new())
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
    webhook_url: String,
    lifecycle: CancellationToken,
    abort_handlers: CancellationToken,
    server_handle: Mutex<BackgroundTask<Result<()>>>,
}

#[cfg(feature = "http-server")]
impl HttpConsumer {
    /// Add a subscription to this consumer's callback URL.
    ///
    /// Exact repeats are local no-ops. Adding a topic or changing a mode
    /// while subscribed returns [`Error::Unsupported`] without contacting
    /// Runtime, even when another endpoint is available.
    /// Pass all topics to [`HttpClient::consumer`] at startup when possible.
    /// Use [`Self::resubscribe`] to recover a lost registration.
    pub async fn subscribe(&self, subscription: Subscription) -> Result<()> {
        self.registration
            .subscribe(subscription, self.webhook_url.clone())
            .await
    }

    /// Restore all topics on the original Runtime node without restarting
    /// the callback server. Only call this after confirming the Runtime lost
    /// the registration. Repeating a healthy registration can stop delivery
    /// for the group. See [`WebhookRegistration::resubscribe`] for retry and
    /// cleanup behavior.
    pub async fn resubscribe(&self) -> Result<()> {
        self.registration.resubscribe(&self.webhook_url).await
    }

    /// Remove a subscription from this consumer's callback URL.
    ///
    /// The topic, delivery mode and delivery type must match the original
    /// subscription. A mismatch returns [`Error::InvalidArgument`] locally.
    ///
    /// If the same Runtime endpoint owns multiple topics for this handle,
    /// returns [`Error::Unsupported`] without contacting Runtime. Use
    /// [`close`](Self::close) to unregister the entire group.
    /// After successful removal, late callbacks for this topic request a
    /// retry without entering the handler. Already running handlers may finish.
    pub async fn unsubscribe(&self, subscription: Subscription) -> Result<()> {
        self.registration
            .unsubscribe(subscription, self.webhook_url.clone())
            .await
    }

    /// Return the URL registered with EventMesh.
    pub fn webhook_url(&self) -> &str {
        &self.webhook_url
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
    pub async fn close(&self) -> Result<()> {
        let unregister_result = self.registration.unsubscribe_all().await;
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
