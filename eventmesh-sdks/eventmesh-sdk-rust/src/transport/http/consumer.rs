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

//! Registration and heartbeat lifecycle for one HTTP consumer role.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::common::status_code::RequestCode;
use crate::config::ConsumerOptions;
use crate::error::{Error, Result};
use crate::model::EventMeshProtocolType;
use crate::subscription::{DeliveryMode, Subscription};
use crate::transport::http::client::{HttpClient, RuntimeEndpoint};
use crate::transport::http::codec::{self, uri};
use crate::transport::task::BackgroundTask;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const HEARTBEAT_INITIAL_DELAY: Duration = Duration::from_secs(10);

#[derive(Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Running,
    Closing,
    Closed,
}

/// The lock spans remote operations and their local commits, including
/// heartbeats. A confirmed unsubscribe therefore precedes every later snapshot.
#[derive(Default)]
struct Registrations {
    phase: Phase,
    // A second SUBSCRIBE for the same group on a Runtime node can stop
    // RocketMQ delivery for the whole group, even when Runtime returns success.
    batches: HashMap<RuntimeEndpoint, RegistrationBatch>,
}

struct RegistrationBatch {
    url: String,
    topics: HashMap<String, DeliveryMode>,
}

impl RegistrationBatch {
    fn unsubscribe_body(&self, group: &str) -> Vec<(String, String)> {
        let topics: Vec<_> = self.topics.keys().cloned().collect();
        codec::encode_unsubscribe(&topics, &self.url, group)
    }
}

impl Registrations {
    fn ensure_running(&self, shutdown: &CancellationToken) -> Result<()> {
        if self.phase != Phase::Running || shutdown.is_cancelled() {
            return Err(Error::ChannelClosed("HTTP registration is closed".into()));
        }
        Ok(())
    }
}

/// Registration and heartbeat manager for an application-owned webhook URL.
pub struct WebhookRegistration {
    client: HttpClient,
    options: ConsumerOptions,
    registrations: Arc<Mutex<Registrations>>,
    shutdown: CancellationToken,
    heartbeat_handle: Mutex<BackgroundTask<()>>,
}

impl WebhookRegistration {
    /// Create a registration role using the client's shared connection pool.
    pub(crate) fn new(
        client: HttpClient,
        options: ConsumerOptions,
        shutdown: CancellationToken,
    ) -> Result<Self> {
        options.validate()?;
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
            Error::Config("HTTP consumer construction requires an active Tokio runtime".into())
        })?;
        let registrations = Arc::new(Mutex::new(Registrations::default()));
        let heartbeat_handle = spawn_heartbeat(
            &runtime,
            client.clone(),
            options.clone(),
            registrations.clone(),
            shutdown.clone(),
        );
        Ok(Self {
            client,
            options,
            registrations,
            shutdown,
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat_handle)),
        })
    }

    /// Register a subscription to an application-owned callback URL.
    ///
    /// Use [`subscribe_all`](Self::subscribe_all) for multiple topics. The same
    /// restrictions on changing an existing registration apply here.
    pub async fn subscribe(
        &self,
        subscription: Subscription,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        self.subscribe_all([subscription], webhook_url).await
    }

    /// Register all topics for one callback in a single HTTP request.
    ///
    /// Supply distinct asynchronous topics. Each Runtime endpoint can accept
    /// one active batch per handle. A second registration on the same node can
    /// stop delivery for the entire group. Use a dedicated consumer group per
    /// handle, and list each Runtime node only once in the client configuration.
    ///
    /// Repeating an already confirmed topic, URL and mode succeeds locally.
    /// New topics go to an unused endpoint. Changing an existing mode or adding
    /// topics without an unused endpoint returns [`Error::Unsupported`] before
    /// sending any request. Heartbeats and cleanup use the accepting node.
    pub async fn subscribe_all(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        let mut items: Vec<_> = subscriptions.into_iter().collect();
        let url = webhook_url.into();
        crate::webhook::validate_registration(&items, &url)?;
        let mut topics = HashMap::with_capacity(items.len());
        for item in &items {
            if topics
                .insert(item.topic.clone(), item.delivery_mode)
                .is_some()
            {
                return Err(Error::InvalidArgument(format!(
                    "duplicate topic {:?} in HTTP registration",
                    item.topic,
                )));
            }
        }

        let mut registrations = self.registrations.lock().await;
        registrations.ensure_running(&self.shutdown)?;
        for batch in registrations
            .batches
            .values()
            .filter(|batch| batch.url == url)
        {
            for item in &items {
                if let Some(mode) = batch.topics.get(&item.topic) {
                    if *mode != item.delivery_mode {
                        return Err(Error::Unsupported(format!(
                            "cannot change HTTP delivery mode for active topic {:?}",
                            item.topic,
                        )));
                    }
                    topics.remove(&item.topic);
                }
            }
        }
        if topics.is_empty() {
            return Ok(());
        }
        let endpoint = self
            .client
            .registration_candidates()
            .find(|endpoint| !registrations.batches.contains_key(endpoint))
            .ok_or_else(|| Error::Unsupported(
                "incremental HTTP registration can stop delivery; register topics together or use a separate consumer group".into(),
            ))?;
        items.retain(|item| topics.contains_key(&item.topic));
        let body = codec::encode_subscribe(&items, &url, self.options.group());
        control_request(&self.client, &endpoint, RequestCode::SUBSCRIBE, &body).await?;
        registrations
            .batches
            .insert(endpoint, RegistrationBatch { url, topics });
        Ok(())
    }

    /// Signal the heartbeat task to stop without unregistering remotely.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Wait for the heartbeat task to stop and report task failure.
    ///
    /// Cancelling this wait preserves task ownership and pending results. Call
    /// `join()` again to finish waiting, or drop the registration to abort its task.
    pub async fn join(&self) -> Result<()> {
        let mut task = self.heartbeat_handle.lock().await;
        task.wait().await;
        self.shutdown.cancel();
        task.take_result()
            .unwrap_or(Ok(()))
            .map_err(|error| Error::ChannelClosed(format!("HTTP heartbeat task panicked: {error}")))
    }

    /// Remove a registration using the same URL supplied to [`subscribe`](Self::subscribe).
    ///
    /// If this handle tracks another registration on the same Runtime endpoint,
    /// returns [`Error::Unsupported`] without sending a request. Runtime can drop
    /// the entire group when the last callback for one topic is removed. Use
    /// [`close`](Self::close) for all registrations or separate consumer groups
    /// for independent lifecycles. Other handles' registrations are not visible.
    pub async fn unsubscribe(
        &self,
        subscription: Subscription,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        subscription.validate()?;
        let url = webhook_url.into();
        crate::webhook::validate_webhook_url(&url)?;
        let mut registrations = self.registrations.lock().await;
        registrations.ensure_running(&self.shutdown)?;
        let Some((endpoint, batch)) = registrations
            .batches
            .iter()
            .find(|(_, batch)| batch.url == url && batch.topics.contains_key(&subscription.topic))
        else {
            return Err(Error::InvalidArgument(format!(
                "topic {:?} is not subscribed to webhook URL {url:?}",
                subscription.topic,
            )));
        };
        if batch.topics.len() > 1 {
            return Err(Error::Unsupported(
                "HTTP partial unsubscribe can remove the entire group on this Runtime endpoint; use close() or separate consumer groups".into(),
            ));
        }
        let endpoint = endpoint.clone();
        let body = batch.unsubscribe_body(self.options.group());
        control_request(&self.client, &endpoint, RequestCode::UNSUBSCRIBE, &body).await?;
        registrations.batches.remove(&endpoint);
        Ok(())
    }

    /// Drain a submitted heartbeat, stop scheduling, unregister, and join.
    ///
    /// Subscription changes are rejected once closing begins. Failed remote
    /// unregisters remain tracked and can be retried by calling `close` again.
    pub async fn close(&self) -> Result<()> {
        let unregister_result = self.unsubscribe_all().await;
        self.shutdown();
        let join_result = self.join().await;
        combine_cleanup_results(unregister_result, join_result)
    }

    /// Quiesce heartbeats before the final remote unregister. This lock waits
    /// for any submitted heartbeat to complete; cancelling a request would not
    /// undo its remote side effect. Failed registrations remain retryable by a
    /// subsequent close, while new subscriptions are rejected once closing starts.
    pub(crate) async fn unsubscribe_all(&self) -> Result<()> {
        let mut registrations = self.registrations.lock().await;
        registrations.phase = Phase::Closing;
        self.shutdown.cancel();
        let endpoints: Vec<_> = registrations.batches.keys().cloned().collect();
        let mut first_error = None;
        for endpoint in endpoints {
            let body = registrations.batches[&endpoint].unsubscribe_body(self.options.group());
            match control_request(&self.client, &endpoint, RequestCode::UNSUBSCRIBE, &body).await {
                Ok(_) => {
                    registrations.batches.remove(&endpoint);
                }
                Err(error) if first_error.is_none() => first_error = Some(error),
                Err(_) => {}
            }
        }
        registrations.phase = Phase::Closed;
        first_error.map_or(Ok(()), Err)
    }
}

impl Drop for WebhookRegistration {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

pub(crate) fn combine_cleanup_results(operation: Result<()>, shutdown: Result<()>) -> Result<()> {
    match (operation, shutdown) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(operation), Err(shutdown)) => Err(Error::Cleanup {
            operation: Box::new(operation),
            shutdown: Box::new(shutdown),
        }),
    }
}

async fn control_request(
    client: &HttpClient,
    endpoint: &RuntimeEndpoint,
    code: i32,
    body: &[(String, String)],
) -> Result<()> {
    let config = client.config();
    let headers = codec::build_headers(
        code,
        EventMeshProtocolType::EventMeshMessage,
        config.identity(),
        config.credentials(),
    );
    let path = if code == RequestCode::HEARTBEAT {
        uri::HEARTBEAT
    } else {
        uri::ROOT
    };
    let text = client
        .post_form_to(endpoint, path, body, &headers, config.request_timeout())
        .await?;
    let response = codec::parse_response(&text)?;
    if !response.is_success() {
        return Err(Error::Server {
            code: response.code.unwrap_or(-1) as i32,
            message: response
                .message
                .unwrap_or_else(|| "HTTP control operation failed".into()),
        });
    }
    Ok(())
}

fn spawn_heartbeat(
    runtime: &tokio::runtime::Handle,
    client: HttpClient,
    options: ConsumerOptions,
    registrations: Arc<Mutex<Registrations>>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    runtime.spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(HEARTBEAT_INITIAL_DELAY) => {}
            _ = shutdown.cancelled() => return,
        }
        loop {
            let state = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                state = registrations.lock() => state,
            };
            if state.ensure_running(&shutdown).is_err() {
                return;
            }
            // A slow node must not delay heartbeats to other nodes. Keep the
            // registration lock until all submitted requests have completed.
            let mut requests = JoinSet::new();
            for (endpoint, batch) in &state.batches {
                let items: Vec<_> = batch
                    .topics
                    .keys()
                    .map(|topic| (topic.clone(), batch.url.clone()))
                    .collect();
                let body = codec::encode_heartbeat(&items, options.group());
                let client = client.clone();
                let endpoint = endpoint.clone();
                let count = items.len();
                requests.spawn(async move {
                    match control_request(&client, &endpoint, RequestCode::HEARTBEAT, &body).await {
                        Ok(_) => debug!(?endpoint, count, "HTTP heartbeat ok"),
                        Err(error) => warn!(?endpoint, %error, "HTTP heartbeat failed"),
                    }
                });
            }
            requests.join_all().await;
            drop(state);
            tokio::select! {
                _ = tokio::time::sleep(HEARTBEAT_INTERVAL) => {}
                _ = shutdown.cancelled() => return,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscription::DeliveryType;

    #[cfg(feature = "http-server")]
    #[tokio::test]
    async fn heartbeat_unsubscribe_and_close_retry_use_the_registering_node() {
        use crate::config::{Endpoint, EndpointSet, HttpConfig, LoadBalance};
        use crate::model::HeartbeatItem;
        use axum::{http::HeaderMap, routing::post, Form, Router};
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::mpsc;

        let mut endpoints = Vec::new();
        let mut servers = Vec::new();
        let (hits, mut requests) = mpsc::unbounded_channel();
        for node in ["a", "b"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            // The first two weighted picks both return A. The second new
            // registration must therefore search for the unused node B.
            endpoints.push(
                Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port())
                    .unwrap()
                    .with_weight(if node == "a" { 3 } else { 1 })
                    .unwrap(),
            );
            let reject_once = Arc::new(AtomicBool::new(node == "b"));
            let hits = hits.clone();
            let handler = move |headers: HeaderMap, Form(body): Form<HashMap<String, String>>| {
                let hits = hits.clone();
                let reject_once = reject_once.clone();
                async move {
                    let code = headers["code"].to_str().unwrap().parse::<i32>().unwrap();
                    hits.send((node, code, body)).unwrap();
                    if code == RequestCode::UNSUBSCRIBE
                        && reject_once.swap(false, Ordering::Relaxed)
                    {
                        r#"{"retCode":17}"#
                    } else {
                        r#"{"retCode":0}"#
                    }
                }
            };
            let app = Router::new()
                .route(uri::ROOT, post(handler.clone()))
                .route(uri::HEARTBEAT, post(handler));
            servers.push(tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap()
            }));
        }
        let client = HttpClient::new(
            HttpConfig::new(EndpointSet::new(endpoints).unwrap())
                .with_load_balance(LoadBalance::WeightedRoundRobin),
        )
        .unwrap();
        let registration = client
            .webhook_registration(ConsumerOptions::new("group"))
            .unwrap();
        let url = "http://127.0.0.1:8080/callback";
        registration
            .subscribe(Subscription::new("orders"), url)
            .await
            .unwrap();
        assert_eq!(requests.try_recv().unwrap().0, "a");
        assert!(matches!(
            registration
                .subscribe_all(
                    [
                        Subscription::new("payments"),
                        Subscription::new("orders").with_delivery_mode(DeliveryMode::Broadcast),
                    ],
                    url,
                )
                .await,
            Err(Error::Unsupported(_))
        ));
        assert!(requests.try_recv().is_err());
        registration
            .subscribe_all(
                [
                    Subscription::new("orders"),
                    Subscription::new("payments"),
                    Subscription::new("receipts"),
                ],
                url,
            )
            .await
            .unwrap();
        let (node, code, body) = requests.try_recv().unwrap();
        assert_eq!((node, code), ("b", RequestCode::SUBSCRIBE));
        assert_eq!(
            serde_json::from_str::<Vec<Subscription>>(&body["topic"]).unwrap(),
            [Subscription::new("payments"), Subscription::new("receipts")]
        );
        // Re-registering must not send a second request to either node.
        registration
            .subscribe(Subscription::new("payments"), url)
            .await
            .unwrap();
        assert!(requests.try_recv().is_err());

        tokio::time::pause();
        tokio::time::advance(HEARTBEAT_INITIAL_DELAY).await;
        tokio::time::resume();
        let mut heartbeats = HashMap::new();
        for _ in 0..2 {
            let (node, code, body) = tokio::time::timeout(Duration::from_secs(2), requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(code, RequestCode::HEARTBEAT);
            let items: Vec<HeartbeatItem> =
                serde_json::from_str(&body["heartbeatEntities"]).unwrap();
            let mut topics: Vec<_> = items.into_iter().map(|item| item.topic).collect();
            topics.sort();
            heartbeats.insert(node, topics);
        }
        assert_eq!(heartbeats["a"], ["orders"]);
        assert_eq!(heartbeats["b"], ["payments", "receipts"]);

        // Removing the last callback for payments would also drop receipts.
        assert!(matches!(
            registration
                .unsubscribe(Subscription::new("payments"), url)
                .await,
            Err(Error::Unsupported(_))
        ));
        assert!(requests.try_recv().is_err());
        // A separate node can still unregister its only topic independently.
        registration
            .unsubscribe(Subscription::new("orders"), url)
            .await
            .unwrap();
        let (node, code, body) = requests.try_recv().unwrap();
        assert_eq!((node, code), ("a", RequestCode::UNSUBSCRIBE));
        assert_eq!(body["url"], url);
        assert_eq!(body["topic"], r#"["orders"]"#);
        let other_url = "http://127.0.0.1:8081/shipments";
        registration
            .subscribe(Subscription::new("shipments"), other_url)
            .await
            .unwrap();
        assert_eq!(requests.try_recv().unwrap().0, "a");

        let mut next_unsubscribe = || {
            let (node, code, body) = requests.try_recv().unwrap();
            assert_eq!(code, RequestCode::UNSUBSCRIBE);
            assert_eq!(body["url"], if node == "a" { other_url } else { url });
            let mut topics = serde_json::from_str::<Vec<String>>(&body["topic"]).unwrap();
            topics.sort();
            (node, topics)
        };
        assert!(matches!(
            registration.close().await,
            Err(Error::Server { code: 17, .. })
        ));
        let closed = HashMap::from([next_unsubscribe(), next_unsubscribe()]);
        assert_eq!(closed["a"], ["shipments"]);
        assert_eq!(closed["b"], ["payments", "receipts"]);
        registration.close().await.unwrap();
        let (node, topics) = next_unsubscribe();
        assert_eq!(node, "b");
        assert_eq!(topics, ["payments", "receipts"]);
        assert!(requests.try_recv().is_err());
        for task in servers {
            task.abort();
        }
    }

    fn make_registration() -> WebhookRegistration {
        let endpoints =
            crate::config::EndpointSet::new([
                crate::config::Endpoint::new("127.0.0.1", 10_105).unwrap()
            ])
            .unwrap();
        WebhookRegistration::new(
            HttpClient::new(crate::config::HttpConfig::new(endpoints)).unwrap(),
            ConsumerOptions::new("test-group"),
            CancellationToken::new(),
        )
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_join_preserves_http_heartbeat_panic() {
        let consumer = make_registration();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        *consumer.heartbeat_handle.lock().await = BackgroundTask::new(tokio::spawn(async move {
            released.await.unwrap();
            panic!("heartbeat regression");
        }));
        for _ in 0..2 {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), consumer.join())
                    .await
                    .is_err()
            );
            consumer.shutdown();
        }
        release.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), consumer.join())
            .await
            .unwrap();
        assert!(matches!(result, Err(Error::ChannelClosed(message))
            if message.contains("heartbeat regression")));
    }

    #[tokio::test]
    async fn registration_rejects_sync_subscription() {
        let consumer = make_registration();
        let item = Subscription::new("sync-topic").with_delivery_type(DeliveryType::Sync);
        let result = consumer.subscribe(item, "http://localhost:9999/cb").await;
        assert!(result.is_err());
        match result.unwrap_err() {
            Error::Unsupported(msg) => {
                assert!(msg.contains("request/reply"));
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn registration_rejects_mixed_sync_and_async() {
        let consumer = make_registration();
        let items = vec![
            Subscription::new("async-topic"),
            Subscription::new("sync-topic").with_delivery_type(DeliveryType::Sync),
        ];
        let result = consumer
            .subscribe_all(items, "http://localhost:9999/cb")
            .await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::Unsupported(_)));
    }

    #[tokio::test]
    async fn registration_rejects_empty_items() {
        let consumer = make_registration();
        let result = consumer.subscribe_all([], "http://localhost:9999/cb").await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn registration_rejects_duplicate_topics_within_one_batch() {
        let registration = make_registration();
        let result = registration
            .subscribe_all(
                [Subscription::new("orders"), Subscription::new("orders")],
                "http://localhost:9999/cb",
            )
            .await;
        assert!(matches!(result, Err(Error::InvalidArgument(_))));
    }

    #[tokio::test]
    async fn registration_validates_topics_and_callback_urls() {
        let registration = make_registration();
        for (topic, url) in [("", "http://localhost:9999/cb"), ("orders", "/callback")] {
            assert!(matches!(
                registration.subscribe(Subscription::new(topic), url).await,
                Err(Error::InvalidArgument(_))
            ));
            assert!(matches!(
                registration
                    .unsubscribe(Subscription::new(topic), url)
                    .await,
                Err(Error::InvalidArgument(_))
            ));
        }
    }
}
