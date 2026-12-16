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

#[cfg(all(test, feature = "http-server"))]
use crate::config::HttpConfig;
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
#[cfg(all(test, feature = "http-server"))]
use std::sync::Arc;
#[cfg(feature = "http-server")]
use tokio::sync::Mutex;
#[cfg(all(test, feature = "http-server"))]
use tokio::task::JoinHandle;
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
        webhook.validate()?;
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

        let task_lifecycle = lifecycle.clone();
        let server_handle = tokio::spawn(async move {
            let result = server.await;
            task_lifecycle.cancel();
            result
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
        self.registration.shutdown();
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
        // A panicked server task cannot cancel the lifecycle token itself.
        // Cancel it here so heartbeat shutdown is guaranteed before returning.
        self.lifecycle.cancel();
        self.registration.shutdown();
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
        self.lifecycle.cancel();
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
mod tests {
    use super::*;
    use axum::{extract::State, http::HeaderMap, routing::post, Form, Json, Router};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    #[derive(Clone)]
    struct RuntimeState {
        codes: Arc<Mutex<Vec<i32>>>,
        subscribe_code: i32,
        rejected_unsubscribes_remaining: Arc<AtomicUsize>,
    }

    async fn runtime_reply(
        State(state): State<RuntimeState>,
        headers: HeaderMap,
        Form(body): Form<HashMap<String, String>>,
    ) -> Json<serde_json::Value> {
        let code = headers
            .get("code")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or_default();
        state.codes.lock().await.push(code);
        if code == crate::common::status_code::RequestCode::MSG_SEND_ASYNC
            && body.get("content").is_some_and(String::is_empty)
        {
            return Json(serde_json::json!({"retCode": 15, "retMsg": "empty message body"}));
        }
        let reject_unsubscribe = if code == crate::common::status_code::RequestCode::UNSUBSCRIBE {
            let counter = &state.rejected_unsubscribes_remaining;
            let mut remaining = counter.load(Ordering::Relaxed);
            loop {
                if remaining == 0 {
                    break false;
                }
                match counter.compare_exchange_weak(
                    remaining,
                    remaining - 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break true,
                    Err(actual) => remaining = actual,
                }
            }
        } else {
            false
        };
        let ret_code = if code == crate::common::status_code::RequestCode::SUBSCRIBE {
            state.subscribe_code
        } else if reject_unsubscribe {
            17
        } else {
            0
        };
        Json(serde_json::json!({"retCode": ret_code, "retMsg": "test"}))
    }

    async fn mock_runtime(
        subscribe_code: i32,
        rejected_unsubscribes: usize,
    ) -> (HttpClient, Arc<Mutex<Vec<i32>>>, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let codes = Arc::new(Mutex::new(Vec::new()));
        let state = RuntimeState {
            codes: Arc::clone(&codes),
            subscribe_code,
            rejected_unsubscribes_remaining: Arc::new(AtomicUsize::new(rejected_unsubscribes)),
        };
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new()
                    .route("/", post(runtime_reply))
                    .with_state(state),
            )
            .await
            .unwrap();
        });
        let endpoint = crate::config::Endpoint::new("127.0.0.1", address.port()).unwrap();
        let endpoints = crate::config::EndpointSet::new([endpoint]).unwrap();
        let client = HttpClient::new(HttpConfig::new(endpoints)).unwrap();
        (client, codes, task)
    }

    fn available_address() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        address
    }

    #[test]
    fn webhook_registration_returns_error_without_a_tokio_runtime() {
        let endpoint = crate::config::Endpoint::new("127.0.0.1", 10_104).unwrap();
        let endpoints = crate::config::EndpointSet::new([endpoint]).unwrap();
        let client = HttpClient::new(HttpConfig::new(endpoints)).unwrap();

        let result = client.webhook_registration(ConsumerOptions::new("consumer-group"));

        assert!(matches!(
            result,
            Err(Error::Config(message)) if message.contains("active Tokio runtime")
        ));
    }

    #[test]
    fn cleanup_result_preserves_one_or_both_failures() {
        assert!(combine_cleanup_results(Ok(()), Ok(())).is_ok());

        let operation_only =
            combine_cleanup_results(Err(Error::InvalidArgument("unregister".into())), Ok(()));
        assert!(matches!(
            operation_only,
            Err(Error::InvalidArgument(message)) if message == "unregister"
        ));

        let shutdown_only =
            combine_cleanup_results(Ok(()), Err(Error::ChannelClosed("join".into())));
        assert!(matches!(
            shutdown_only,
            Err(Error::ChannelClosed(message)) if message == "join"
        ));

        let both = combine_cleanup_results(
            Err(Error::InvalidArgument("unregister".into())),
            Err(Error::ChannelClosed("join".into())),
        );
        match both {
            Err(Error::Cleanup {
                operation,
                shutdown,
            }) => {
                assert!(matches!(
                    *operation,
                    Error::InvalidArgument(ref message) if message == "unregister"
                ));
                assert!(matches!(
                    *shutdown,
                    Error::ChannelClosed(ref message) if message == "join"
                ));
            }
            other => panic!("expected combined cleanup error, got {other:?}"),
        }
    }

    #[tokio::test]
    #[cfg(feature = "cloud_events")]
    async fn publish_keeps_http_version_independent_of_cloud_event_version() {
        use crate::config::{Endpoint, EndpointSet};
        use cloudevents::{EventBuilder, EventBuilderV03, EventBuilderV10};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
        let (tx, mut requests) = mpsc::unbounded_channel();
        let handler = move |headers: HeaderMap, Form(body): Form<HashMap<String, String>>| async move {
            tx.send((headers, body)).unwrap();
            Json(serde_json::json!({"retCode": 0}))
        };
        let runtime = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/", post(handler)))
                .await
                .unwrap();
        });
        let client =
            HttpClient::new(HttpConfig::new(EndpointSet::new([endpoint]).unwrap())).unwrap();
        let producer = client.producer(ProducerOptions::new("group")).unwrap();
        let event = EventBuilderV10::new()
            .id("event-id")
            .source("urn:test")
            .ty("test")
            .subject("orders")
            .data("text/plain", "created")
            .build()
            .unwrap();
        let legacy = EventBuilderV03::from(event.clone()).build().unwrap();
        for (event, version) in [(legacy, "0.3"), (event, "1.0")] {
            producer.publish(event.into()).await.unwrap();
            let (headers, form) = requests.try_recv().unwrap();
            assert_eq!(headers["version"], "1.0");
            assert_eq!(headers["protocolversion"], version);
            let body: serde_json::Value = serde_json::from_str(&form["content"]).unwrap();
            assert_eq!(body["specversion"], version);
        }
        runtime.abort();
    }

    #[tokio::test]
    async fn empty_native_payload_reaches_runtime_and_preserves_storage_rejection() {
        let (client, _, runtime) = mock_runtime(0, 0).await;
        let producer = client.producer(ProducerOptions::new("group")).unwrap();
        let message = crate::EventMeshMessage::new("orders", "").unwrap();
        assert!(matches!(
            producer.publish(message.into()).await,
            Err(Error::Server { code: 15, message }) if message == "empty message body"
        ));
        runtime.abort();
    }

    #[tokio::test]
    async fn invalid_native_property_names_never_reach_runtime() {
        let (client, codes, runtime) = mock_runtime(0, 0).await;
        let producer = client.producer(ProducerOptions::new("group")).unwrap();
        let message = crate::EventMeshMessage::new("orders", "created")
            .unwrap()
            .with_property("order_id", "42")
            .unwrap();
        assert!(matches!(
            producer.publish(message.into()).await,
            Err(Error::InvalidMessage(message)) if message.contains("order_id")
        ));
        assert!(codes.lock().await.is_empty());
        runtime.abort();
    }

    #[tokio::test]
    async fn webhook_serves_advertised_path_or_explicit_proxy_target() {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let address = "127.0.0.1:0".parse().unwrap();
        let server = WebhookServer::bind(address, |_| async { Ok(()) })
            .await
            .unwrap();
        let public = server
            .url()
            .replace("/eventmesh/callback", "/orders?source=mesh");
        let server = server.with_advertise_url(&public);
        let task = tokio::spawn(async move { server.await });
        // Standalone servers accept notifications without any registration.
        assert_eq!(push_ack(&public, "t").await, 1);
        task.abort();

        let server = WebhookServer::bind(address, |_| async { Ok(()) })
            .await
            .unwrap();
        let bound = reqwest::Url::parse(&server.url()).unwrap();
        let server = server
            .with_local_path("/internal")
            .with_advertise_url("https://proxy.example/orders");
        assert_eq!(server.url(), "https://proxy.example/orders");
        let task = tokio::spawn(async move { server.await });
        for (path, status) in [("/internal", 200), ("/orders", 404)] {
            assert_eq!(
                http.post(bound.join(path).unwrap())
                    .body("topic=t&content=x")
                    .send()
                    .await
                    .unwrap()
                    .status(),
                status
            );
        }
        task.abort();
    }

    #[tokio::test]
    async fn webhook_limit_counts_encoded_bytes_before_dispatch() {
        let (client, _, runtime) = mock_runtime(0, 0).await;
        let address = "127.0.0.1:0".parse().unwrap();
        let content = "中".repeat(240_000);
        let form =
            serde_urlencoded::to_string([("topic", "orders"), ("content", &content)]).unwrap();
        assert!(content.len() < 2 * 1024 * 1024 && form.len() > 2 * 1024 * 1024);
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let post = |url: &str| http.post(url).body(form.clone()).send();

        let server = WebhookServer::bind(address, |_| async { Ok(()) })
            .await
            .unwrap();
        let url = server.url();
        let task = tokio::spawn(async move { server.await });
        assert_eq!(post(&url).await.unwrap().status(), 413);
        task.abort();

        let (tx, mut rx) = mpsc::unbounded_channel();
        let consumer = client
            .consumer(
                ConsumerOptions::new("group"),
                WebhookOptions::new(address)
                    .with_local_path("/orders")
                    .with_max_body_bytes(form.len()),
                [Subscription::new("orders")],
                crate::webhook::notification_handler(move |msg| {
                    let tx = tx.clone();
                    async move {
                        tx.send(msg).unwrap();
                        Ok(())
                    }
                }),
            )
            .await
            .unwrap();
        let url = consumer.webhook_url();
        assert!(url.ends_with("/orders"));
        assert_eq!(post(url).await.unwrap().status(), 200);
        let message = rx.try_recv().unwrap();
        assert_eq!(message.as_event_mesh().unwrap().content(), content);
        let over = http
            .post(url)
            .body(format!("{form}x"))
            .send()
            .await
            .unwrap();
        assert_eq!(over.status(), 413);
        assert!(rx.try_recv().is_err());
        consumer.close().await.unwrap();
        runtime.abort();
    }

    #[tokio::test]
    async fn managed_consumer_binds_before_registering() {
        let (client, codes, runtime) = mock_runtime(0, 0).await;
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = occupied.local_addr().unwrap();

        let result = client
            .consumer(
                ConsumerOptions::new("group"),
                WebhookOptions::new(address),
                [Subscription::new("orders")],
                |_message| async { Ok(()) },
            )
            .await;

        assert!(matches!(result, Err(Error::Io(_))));
        assert!(
            codes.lock().await.is_empty(),
            "registration must not start before bind"
        );
        runtime.abort();
    }

    #[tokio::test]
    async fn managed_resubscribe_keeps_the_bound_callback() {
        use crate::common::status_code::RequestCode;

        let (client, codes, runtime) = mock_runtime(0, 0).await;
        let consumer = client
            .consumer(
                ConsumerOptions::new("group"),
                WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                [Subscription::new("orders"), Subscription::new("payments")],
                |_message| async { Ok(()) },
            )
            .await
            .unwrap();
        let url = consumer.webhook_url().to_owned();
        consumer.resubscribe().await.unwrap();
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url)
            .form(&[("content", "created"), ("topic", "orders")])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        consumer.close().await.unwrap();
        assert_eq!(
            *codes.lock().await,
            [
                RequestCode::SUBSCRIBE,
                RequestCode::SUBSCRIBE,
                RequestCode::UNSUBSCRIBE,
            ]
        );
        runtime.abort();
    }

    #[tokio::test]
    async fn managed_consumer_keeps_serving_after_rejecting_incremental_registration() {
        use crate::config::{EndpointSet, LoadBalance};
        let (first, codes, runtime) = mock_runtime(0, 0).await;
        let (second, other_codes, other_runtime) = mock_runtime(0, 0).await;
        let endpoints = EndpointSet::new(
            [first, second].map(|client| client.config().endpoints().endpoints()[0].clone()),
        )
        .unwrap();
        let client = HttpClient::new(
            HttpConfig::new(endpoints).with_load_balance(LoadBalance::WeightedRoundRobin),
        )
        .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let consumer = client
            .consumer(
                ConsumerOptions::new("group"),
                WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                [Subscription::new("orders")],
                crate::webhook::notification_handler(move |message| {
                    let tx = tx.clone();
                    async move {
                        if message.as_event_mesh().unwrap().content() == "retry" {
                            return Err(Error::InvalidMessage("retry later".into()));
                        }
                        tx.send(message).unwrap();
                        Ok(())
                    }
                }),
            )
            .await
            .unwrap();

        assert!(matches!(
            consumer.subscribe(Subscription::new("payments")).await,
            Err(Error::Unsupported(_))
        ));
        consumer
            .subscribe(Subscription::new("orders"))
            .await
            .unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        for (encoded_content, ack) in [("invalid%FF", 2), ("retry", 2), ("created", 1)] {
            let receipt: serde_json::Value = http
                .post(consumer.webhook_url())
                .header("content-type", "application/x-www-form-urlencoded")
                .body(format!("topic=orders&content={encoded_content}"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(receipt["retCode"], ack);
        }
        let received = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.as_event_mesh().unwrap().content(), "created");

        consumer.close().await.unwrap();
        let codes = codes.lock().await.clone();
        assert_eq!(
            codes,
            [
                crate::common::status_code::RequestCode::SUBSCRIBE,
                crate::common::status_code::RequestCode::UNSUBSCRIBE,
            ]
        );
        assert!(other_codes.lock().await.is_empty());
        runtime.abort();
        other_runtime.abort();
    }

    #[tokio::test]
    async fn managed_callback_refuses_late_retries_after_unsubscribe_and_topic_change() {
        let (client, _, runtime) = mock_runtime(0, 0).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let consumer = client
            .consumer(
                ConsumerOptions::new("group"),
                WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                [Subscription::new("orders")],
                crate::webhook::notification_handler(move |msg| {
                    tx.send(msg).unwrap();
                    std::future::ready(Ok(()))
                }),
            )
            .await
            .unwrap();
        let url = consumer.webhook_url();
        assert_eq!(push_ack(url, "orders").await, 1);
        rx.try_recv().unwrap();
        consumer
            .unsubscribe(Subscription::new("orders"))
            .await
            .unwrap();
        assert_eq!(push_ack(url, "orders").await, 2);
        consumer
            .subscribe(Subscription::new("payments"))
            .await
            .unwrap();
        assert_eq!(push_ack(url, "orders").await, 2);
        assert!(rx.try_recv().is_err());
        assert_eq!(push_ack(url, "payments").await, 1);
        assert_eq!(
            rx.try_recv().unwrap().as_event_mesh().unwrap().topic(),
            "payments"
        );
        #[cfg(feature = "cloud_events")]
        {
            let event = r#"{"specversion":"1.0","id":"1","type":"created","source":"urn:test","subject":"payments"}"#;
            for (topic, expected) in [("orders", 2), ("payments", 1)] {
                let form = [
                    ("content", event),
                    ("topic", topic),
                    ("extFields", r#"{"protocoltype":"cloudevents"}"#),
                ];
                assert_eq!(push_form(url, &form).await, expected);
            }
            assert!(matches!(rx.try_recv(), Ok(crate::Message::CloudEvent(_))));
            assert!(rx.try_recv().is_err());
        }
        consumer.close().await.unwrap();
        runtime.abort();
    }

    async fn push_ack(url: &str, topic: &str) -> i64 {
        push_form(url, &[("content", "created"), ("topic", topic)]).await
    }

    async fn push_form(url: &str, fields: &[(&str, &str)]) -> i64 {
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url)
            .form(fields)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap();
        response["retCode"].as_i64().unwrap()
    }

    #[tokio::test]
    async fn managed_close_keeps_callback_running_until_unregister_finishes() {
        let unregister_entered = Arc::new(tokio::sync::Notify::new());
        let unregister_release = Arc::new(tokio::sync::Notify::new());
        let entered = unregister_entered.clone();
        let release = unregister_release.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/",
            post(move |headers: HeaderMap| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    if headers["code"]
                        == crate::common::status_code::RequestCode::UNSUBSCRIBE.to_string()
                    {
                        entered.notify_one();
                        release.notified().await;
                    }
                    Json(serde_json::json!({"retCode": 0}))
                }
            }),
        );
        let runtime = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoint = crate::config::Endpoint::new("127.0.0.1", address.port()).unwrap();
        let endpoints = crate::config::EndpointSet::new([endpoint]).unwrap();
        let client = HttpClient::new(HttpConfig::new(endpoints)).unwrap();
        let consumer = Arc::new(
            client
                .consumer(
                    ConsumerOptions::new("group"),
                    WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                    [Subscription::new("orders")],
                    |_| async { Ok(()) },
                )
                .await
                .unwrap(),
        );
        let closing = consumer.clone();
        let close = tokio::spawn(async move { closing.close().await });
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            unregister_entered.notified(),
        )
        .await
        .unwrap();

        assert_eq!(push_ack(consumer.webhook_url(), "orders").await, 1);
        assert!(!close.is_finished());

        unregister_release.notify_one();
        close.await.unwrap().unwrap();
        runtime.abort();
    }

    #[tokio::test]
    async fn cancelled_join_still_waits_for_inflight_http_handler() {
        let (client, _, runtime) = mock_runtime(0, 0).await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handler_entered = entered.clone();
        let handler_release = release.clone();
        let consumer = client
            .consumer(
                ConsumerOptions::new("group"),
                WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                [Subscription::new("orders")],
                move |_| {
                    let entered = handler_entered.clone();
                    let release = handler_release.clone();
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        Ok(())
                    }
                },
            )
            .await
            .unwrap();
        let url = consumer.webhook_url().to_owned();
        let request = tokio::spawn(async move {
            reqwest::Client::new()
                .post(url)
                .form(&[("content", "created"), ("topic", "orders")])
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified())
            .await
            .unwrap();
        consumer.shutdown();
        for _ in 0..2 {
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(20), consumer.join())
                    .await
                    .is_err(),
                "join must keep waiting for the handler after cancellation"
            );
        }
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(3), consumer.join())
            .await
            .unwrap()
            .unwrap();
        request.await.unwrap();
        runtime.abort();
    }

    #[tokio::test]
    async fn cancelled_join_then_drop_cancels_all_inflight_http_handlers() {
        let (client, _, runtime) = mock_runtime(0, 0).await;
        let (entered, mut running) = mpsc::unbounded_channel();
        let consumer = client
            .consumer(
                ConsumerOptions::new("group"),
                WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                [Subscription::new("orders")],
                move |_| {
                    let entered = entered.clone();
                    async move {
                        let (_alive, dropped) = tokio::sync::oneshot::channel::<()>();
                        entered.send(dropped).unwrap();
                        std::future::pending().await
                    }
                },
            )
            .await
            .unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut requests = Vec::new();
        for _ in 0..2 {
            let request = http
                .post(consumer.webhook_url())
                .form(&[("content", "created"), ("topic", "orders")]);
            requests.push(tokio::spawn(request.send()));
        }
        let deadline = std::time::Duration::from_secs(3);
        let mut handlers = Vec::new();
        for _ in 0..2 {
            let dropped = tokio::time::timeout(deadline, running.recv())
                .await
                .unwrap()
                .unwrap();
            handlers.push(dropped);
        }
        consumer.shutdown();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), consumer.join())
                .await
                .is_err()
        );
        drop(consumer);
        for dropped in handlers {
            tokio::time::timeout(deadline, dropped)
                .await
                .expect("Drop must cancel in-flight handlers")
                .unwrap_err();
        }
        for request in requests {
            let response = tokio::time::timeout(deadline, request)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let reply: serde_json::Value = response.json().await.unwrap();
            assert_eq!(reply["retCode"], 2);
        }
        runtime.abort();
    }

    #[tokio::test]
    async fn managed_consumer_shutdown_only_signals_local_tasks() {
        let (client, codes, runtime) = mock_runtime(0, 0).await;
        let consumer = client
            .consumer(
                ConsumerOptions::new("group"),
                WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                [Subscription::new("orders")],
                |_message| async { Ok(()) },
            )
            .await
            .unwrap();

        consumer.shutdown();
        consumer.join().await.unwrap();

        let codes = codes.lock().await.clone();
        assert!(codes.contains(&crate::common::status_code::RequestCode::SUBSCRIBE));
        assert!(
            !codes.contains(&crate::common::status_code::RequestCode::UNSUBSCRIBE),
            "shutdown must not perform remote cleanup; close owns that operation"
        );
        runtime.abort();
    }

    #[tokio::test]
    async fn managed_startup_cleans_up_possible_registration_and_preserves_failures() {
        for failed_cleanup in [false, true] {
            // Runtime may register the client before reporting subscribe error 19.
            let (client, codes, runtime) = mock_runtime(19, usize::from(failed_cleanup)).await;
            let error = client
                .consumer(
                    ConsumerOptions::new("group"),
                    WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                    [Subscription::new("orders")],
                    |_| async { Ok(()) },
                )
                .await
                .err()
                .expect("subscribe failed");
            assert_eq!(&*codes.lock().await, &[206, 207]);
            match error {
                Error::Cleanup {
                    operation,
                    shutdown,
                } if failed_cleanup => {
                    assert!(matches!(*operation, Error::Server { code: 19, .. }));
                    assert!(matches!(*shutdown, Error::Server { code: 17, .. }));
                }
                Error::Server { code: 19, .. } if !failed_cleanup => {}
                other => panic!("unexpected startup error {other:?}"),
            }
            runtime.abort();
        }
    }

    #[tokio::test]
    async fn registration_failure_stops_managed_server() {
        let (client, codes, runtime) = mock_runtime(7, 0).await;
        let address = available_address();
        let result = client
            .consumer(
                ConsumerOptions::new("group"),
                WebhookOptions::new(address),
                [Subscription::new("orders")],
                |_message| async { Ok(()) },
            )
            .await;
        assert_eq!(
            &*codes.lock().await,
            &[206],
            "validation rejected before registration"
        );
        assert!(matches!(result, Err(Error::Server { .. })));
        assert!(tokio::net::TcpStream::connect(address).await.is_err());
        runtime.abort();
    }

    #[tokio::test]
    async fn cancelled_startup_releases_callback_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let runtime_address = listener.local_addr().unwrap();
        let (registration_tx, mut registration_rx) = mpsc::unbounded_channel();
        let runtime = tokio::spawn(async move {
            let app = Router::new().route(
                "/",
                post(move || {
                    registration_tx.send(()).unwrap();
                    std::future::pending::<&'static str>()
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });
        let endpoint = crate::config::Endpoint::new("127.0.0.1", runtime_address.port()).unwrap();
        let endpoints = crate::config::EndpointSet::new([endpoint]).unwrap();
        let client = HttpClient::new(HttpConfig::new(endpoints)).unwrap();
        let address = available_address();
        let (handler_tx, mut handler_rx) = mpsc::unbounded_channel::<()>();
        let startup = tokio::spawn(async move {
            client
                .consumer(
                    ConsumerOptions::new("group"),
                    WebhookOptions::new(address),
                    [Subscription::new("orders")],
                    move |_message| {
                        let _ = &handler_tx;
                        std::future::ready(Ok(()))
                    },
                )
                .await
        });
        let timeout = std::time::Duration::from_secs(2);
        tokio::time::timeout(timeout, registration_rx.recv())
            .await
            .unwrap()
            .expect("registration must start before cancellation");
        assert!(std::net::TcpListener::bind(address).is_err());
        // Runtime can deliver before returning its subscription response.
        let url = format!("http://{address}/eventmesh/callback");
        assert_eq!(
            tokio::time::timeout(timeout, push_ack(&url, "orders"))
                .await
                .unwrap(),
            1
        );
        assert_eq!(push_ack(&url, "payments").await, 2);

        startup.abort();
        assert!(matches!(startup.await, Err(error) if error.is_cancelled()));

        assert!(tokio::time::timeout(timeout, handler_rx.recv())
            .await
            .expect("cancelled startup must drop its callback handler")
            .is_none());
        let _rebound = tokio::net::TcpListener::bind(address)
            .await
            .expect("cancelled startup must release its callback port");
        runtime.abort();
    }

    #[tokio::test]
    async fn same_node_registration_changes_do_not_interrupt_delivery() {
        use crate::common::status_code::RequestCode;
        use crate::subscription::DeliveryMode;

        let (client, codes, runtime) = mock_runtime(0, 0).await;
        let registration = client
            .webhook_registration(ConsumerOptions::new("consumer-group"))
            .unwrap();
        let url = "http://127.0.0.1:30001/orders";
        let orders = Subscription::new("orders");
        registration.subscribe(orders.clone(), url).await.unwrap();
        registration.subscribe(orders.clone(), url).await.unwrap();
        assert!(matches!(
            registration
                .subscribe(
                    orders.clone().with_delivery_mode(DeliveryMode::Broadcast),
                    url
                )
                .await,
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            registration
                .subscribe_all([orders.clone(), Subscription::new("payments")], url)
                .await,
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            registration
                .subscribe(
                    Subscription::new("payments"),
                    "http://127.0.0.1:30002/payments"
                )
                .await,
            Err(Error::Unsupported(_))
        ));
        assert_eq!(*codes.lock().await, [RequestCode::SUBSCRIBE]);

        registration.unsubscribe(orders.clone(), url).await.unwrap();
        registration.subscribe(orders.clone(), url).await.unwrap();
        registration.close().await.unwrap();
        assert!(matches!(
            registration.subscribe(orders, url).await,
            Err(Error::ChannelClosed(_))
        ));
        assert_eq!(
            *codes.lock().await,
            [
                RequestCode::SUBSCRIBE,
                RequestCode::UNSUBSCRIBE,
                RequestCode::SUBSCRIBE,
                RequestCode::UNSUBSCRIBE,
            ]
        );
        runtime.abort();
    }
}
