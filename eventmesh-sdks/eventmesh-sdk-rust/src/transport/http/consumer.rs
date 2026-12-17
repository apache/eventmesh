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
use std::sync::{Arc, OnceLock};

use tokio::sync::{Mutex, MutexGuard};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::combine_cleanup_results;
use crate::common::status_code::{HttpRetCode, RequestCode};
use crate::config::DEFAULT_HEARTBEAT_INTERVAL;
use crate::error::{Error, Result};
use crate::model::EventMeshProtocolType;
use crate::subscription::{DeliveryMode, Subscription};
use crate::transport::http::client::{HttpClient, RequestFailure};
use crate::transport::http::codec::{self, uri};
use crate::transport::task::BackgroundTask;

type Topics = Arc<HashMap<String, DeliveryMode>>;

#[cfg(feature = "http-server")]
pub(crate) struct CallbackSubscription {
    pub(crate) group: String,
    pub(crate) topics: tokio::sync::watch::Receiver<Topics>,
}

struct Registration {
    client: HttpClient,
    group: String,
    url: String,
    // The first SUBSCRIBE pins the node even if its response is lost.
    // Removing a batch never resets the endpoint.
    endpoint: OnceLock<reqwest::Url>,
    // Hold through each POST and local commit, including heartbeats. A late
    // heartbeat can otherwise recreate a client after a successful removal.
    batch: Mutex<Option<Batch>>,
}

struct Batch {
    topics: Topics,
    state: BatchState,
}

#[derive(PartialEq, Eq)]
enum BatchState {
    Confirmed,
    // A lost registration can be replayed after a definitive rejection.
    NeedsResubscribe,
    // A mutation is in flight or its outcome is unknown. Only cleanup is safe.
    Unconfirmed,
}

impl Registration {
    async fn request(
        &self,
        code: i32,
        body: &[(String, String)],
    ) -> std::result::Result<(), RequestFailure> {
        let endpoint = self
            .endpoint
            .get_or_init(|| self.client.select_endpoint().clone());
        let config = self.client.config();
        let headers = codec::build_headers(
            code,
            EventMeshProtocolType::EventMeshMessage,
            codec::NATIVE_PROTOCOL_VERSION,
            config.identity(),
            config.credentials(),
        );
        let path = if code == RequestCode::HEARTBEAT {
            uri::HEARTBEAT
        } else {
            uri::ROOT
        };
        let text = self
            .client
            .post_control(endpoint, path, body, &headers)
            .await?;
        codec::parse_response(&text)
            .and_then(|response| response.ensure_success("HTTP control operation failed"))
            .map_err(|error| match error {
                // These rejections precede mutation. SubscribeProcessor can
                // return 19 after updating a batch and UnSubscribeProcessor
                // can return 20 after removing it.
                Error::Server {
                    code:
                        HttpRetCode::OVERLOAD
                        | HttpRetCode::INVALID_REQUEST_CODE
                        | HttpRetCode::PROTOCOL_HEADER_ERR
                        | HttpRetCode::PROTOCOL_BODY_ERR
                        | HttpRetCode::PROCESSOR_REJECTED
                        | HttpRetCode::ACL_ERR,
                    ..
                } => RequestFailure::Unchanged(error),
                _ => RequestFailure::Unconfirmed(error),
            })
    }
}

/// One HTTP callback URL, consumer group and Runtime node.
///
/// The first heartbeat tick is 30 seconds after creation, then every 30 seconds.
/// Only a confirmed subscription receives heartbeats. Use separate handles for
/// independent callbacks. When sharing a group, configure distinct Runtime
/// nodes and identical topic and delivery mode sets across all participants.
#[must_use = "dropping the registration stops heartbeats without unregistering"]
pub struct WebhookRegistration {
    registration: Arc<Registration>,
    shutdown: CancellationToken,
    heartbeat_handle: Mutex<BackgroundTask<Result<()>>>,
    // Managed callbacks check topics without locking the registration during a POST.
    #[cfg(feature = "http-server")]
    pub(crate) callback_topics: Option<tokio::sync::watch::Sender<Topics>>,
}

impl WebhookRegistration {
    pub(crate) fn new(
        client: HttpClient,
        group: String,
        url: String,
        lifecycle: CancellationToken,
        runtime: &tokio::runtime::Handle,
    ) -> Result<Self> {
        crate::webhook::validate_webhook_url(&url)?;
        let registration = Arc::new(Registration {
            client,
            group,
            url,
            endpoint: OnceLock::new(),
            batch: Mutex::new(None),
        });
        // Graceful close stops heartbeats before it stops serving callbacks.
        let shutdown = lifecycle.child_token();
        let heartbeat = spawn_heartbeat(runtime, registration.clone(), shutdown.clone(), lifecycle);
        Ok(Self {
            registration,
            shutdown,
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat)),
            #[cfg(feature = "http-server")]
            callback_topics: None,
        })
    }

    /// The callback URL fixed when the handle was created.
    pub fn webhook_url(&self) -> &str {
        &self.registration.url
    }

    async fn active(&self) -> Result<MutexGuard<'_, Option<Batch>>> {
        let batch = self.registration.batch.lock().await;
        if self.shutdown.is_cancelled() {
            return Err(Error::ChannelClosed("HTTP registration is closed".into()));
        }
        Ok(batch)
    }

    async fn for_subscribe(&self) -> Result<MutexGuard<'_, Option<Batch>>> {
        let batch = self.active().await?;
        if batch
            .as_ref()
            .is_some_and(|b| b.state == BatchState::Unconfirmed)
        {
            return Err(Error::Unsupported(
                "HTTP registration is unconfirmed. Call unsubscribe_all() or close() before registering again".into(),
            ));
        }
        Ok(batch)
    }

    /// Register the complete set of distinct asynchronous topics in one POST.
    ///
    /// The first valid call selects a Runtime node for this handle, including
    /// retries and new batches after [`Self::unsubscribe_all`]. A second
    /// subscription on the same node can stop delivery for the whole group.
    /// Repeating a confirmed set in any order succeeds locally. Changing it
    /// requires a successful [`Self::unsubscribe_all`] first.
    ///
    /// Cancellation, a timeout or a Runtime error such as code 19 may leave
    /// the subscription in place. An uncertain batch suspends heartbeats and
    /// blocks registration until [`Self::unsubscribe_all`] or [`Self::close`].
    pub async fn subscribe_all(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
    ) -> Result<()> {
        let items: Vec<_> = subscriptions.into_iter().collect();
        crate::webhook::validate_webhook_subscriptions(&items)?;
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

        let mut slot = self.for_subscribe().await?;
        if let Some(batch) = slot.as_ref() {
            if batch.state == BatchState::NeedsResubscribe {
                return Err(Error::Unsupported(
                    "HTTP registration was lost. Retry resubscribe() or call close()".into(),
                ));
            }
            if *batch.topics == topics {
                return Ok(());
            }
            return Err(Error::Unsupported(
                "cannot change an active HTTP registration. Call unsubscribe_all() first".into(),
            ));
        }
        // Record intent before yielding. Runtime may deliver callbacks before
        // the POST returns, even if the caller later cancels this future.
        let topics = Arc::new(topics);
        #[cfg(feature = "http-server")]
        if let Some(callback) = &self.callback_topics {
            callback.send_replace(topics.clone());
        }
        self.submit(&mut slot, topics, &items).await
    }

    /// Restore the complete batch after a confirmed loss of registration,
    /// for example after a Runtime restart. Heartbeats alone cannot restore it.
    /// Replaying a healthy registration can stop delivery for the entire group.
    ///
    /// A definitive rejection allows another attempt. An uncertain result
    /// requires cleanup with [`Self::unsubscribe_all`] or [`Self::close`].
    pub async fn resubscribe(&self) -> Result<()> {
        let mut slot = self.for_subscribe().await?;
        let topics = slot.as_ref().ok_or_else(not_registered)?.topics.clone();
        let items: Vec<_> = topics
            .iter()
            .map(|(topic, &mode)| Subscription::new(topic).with_delivery_mode(mode))
            .collect();
        self.submit(&mut slot, topics, &items).await
    }

    async fn submit(
        &self,
        slot: &mut Option<Batch>,
        topics: Topics,
        items: &[Subscription],
    ) -> Result<()> {
        let registration = &self.registration;
        let body = codec::encode_subscribe(items, &registration.url, &registration.group);
        // Only a replay has a prior batch to retain on definitive rejection.
        let replay = slot.is_some();
        let batch = slot.insert(Batch {
            topics,
            state: BatchState::Unconfirmed,
        });
        match registration.request(RequestCode::SUBSCRIBE, &body).await {
            Ok(()) => {
                batch.state = BatchState::Confirmed;
                Ok(())
            }
            Err(RequestFailure::Unchanged(error)) => {
                if replay {
                    batch.state = BatchState::NeedsResubscribe;
                } else {
                    self.clear_batch(slot);
                }
                Err(error)
            }
            Err(RequestFailure::Unconfirmed(error)) => Err(error),
        }
    }

    /// Signal the heartbeat task to stop without unregistering remotely.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Wait for the heartbeat task to stop and report task failure.
    ///
    /// Transient transport errors and overload are retried on the next tick.
    /// A permanent rejection, such as an ACL failure, ends the task and returns
    /// the underlying error. Call [`Self::close`] to unregister the tracked batch.
    ///
    /// Only the first completed `join()`, including the one inside [`Self::close`],
    /// receives the task result. Other concurrent or later `join()` calls return
    /// `Ok(())` even if the heartbeat failed.
    /// Cancelling this wait preserves task ownership and pending results. Call
    /// `join()` again to finish waiting, or drop the registration to abort its task.
    pub async fn join(&self) -> Result<()> {
        let mut task = self.heartbeat_handle.lock().await;
        task.wait().await;
        match task.take_result() {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(Error::ChannelClosed(format!(
                "HTTP heartbeat task failed: {error}"
            ))),
            None => Ok(()),
        }
    }

    /// Remove all topics on the original Runtime node. Removing a single
    /// topic can drop a whole group, so a partial removal is never submitted.
    ///
    /// The handle stays open for a new batch. An uncertain result pauses
    /// heartbeats. Retry removal or call [`Self::close`] to finish cleanup.
    pub async fn unsubscribe_all(&self) -> Result<()> {
        let mut slot = self.active().await?;
        self.unregister(&mut slot).await
    }

    /// Drain a submitted heartbeat, stop scheduling, unregister, and join.
    ///
    /// Cleanup includes an unconfirmed batch. Failed removals can be retried
    /// with another `close()`. A delayed registration can still arrive after
    /// a successful removal.
    ///
    /// This calls [`Self::join`] and reports any heartbeat failure still pending.
    /// Cancelling the wait leaves the task result available. After a completed
    /// join, `close()` reports only the outcome of this cleanup attempt.
    pub async fn close(&self) -> Result<()> {
        let unregister_result = self.stop_and_unregister().await;
        let join_result = self.join().await;
        combine_cleanup_results(unregister_result, join_result)
    }

    pub(crate) async fn stop_and_unregister(&self) -> Result<()> {
        let mut slot = self.registration.batch.lock().await;
        self.shutdown();
        if slot.is_none() {
            return Ok(());
        }
        self.unregister(&mut slot).await
    }

    async fn unregister(&self, slot: &mut Option<Batch>) -> Result<()> {
        let batch = slot.as_mut().ok_or_else(not_registered)?;
        let registration = &self.registration;
        let topics: Vec<_> = batch.topics.keys().map(String::as_str).collect();
        let body = codec::encode_unsubscribe(&topics, &registration.url, &registration.group);
        let previous = std::mem::replace(&mut batch.state, BatchState::Unconfirmed);
        match registration.request(RequestCode::UNSUBSCRIBE, &body).await {
            Ok(()) => {
                self.clear_batch(slot);
                Ok(())
            }
            Err(RequestFailure::Unchanged(error)) => {
                batch.state = previous;
                Err(error)
            }
            Err(RequestFailure::Unconfirmed(error)) => Err(error),
        }
    }

    fn clear_batch(&self, slot: &mut Option<Batch>) {
        *slot = None;
        #[cfg(feature = "http-server")]
        if let Some(callback) = &self.callback_topics {
            callback.send_replace(Topics::default());
        }
    }
}

fn not_registered() -> Error {
    Error::InvalidArgument("webhook URL is not registered".into())
}

impl Drop for WebhookRegistration {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn retryable_heartbeat(error: &Error) -> bool {
    match error {
        Error::Timeout(_) | Error::HttpTransport(_) | Error::Io(_) => true,
        Error::Http { status, source, .. } => {
            matches!(status, 408 | 425 | 429 | 500..=599) || (*status < 300 && source.is_some())
        }
        Error::Server {
            code:
                HttpRetCode::OVERLOAD
                | HttpRetCode::STOP
                | HttpRetCode::PROCESSOR_REJECTED
                | HttpRetCode::RUNTIME_ERR
                | HttpRetCode::HEARTBEAT_ERR
                | HttpRetCode::SEND_OVER_LIMIT,
            ..
        } => true,
        _ => false,
    }
}

fn spawn_heartbeat(
    runtime: &tokio::runtime::Handle,
    registration: Arc<Registration>,
    shutdown: CancellationToken,
    lifecycle: CancellationToken,
) -> JoinHandle<Result<()>> {
    // A fatal error or panic must wake a managed consumer waiting for
    // axum to exit. Normal close keeps serving until unregister finishes.
    let stop_on_failure = lifecycle.drop_guard();
    let first = tokio::time::Instant::now() + DEFAULT_HEARTBEAT_INTERVAL;
    runtime.spawn(async move {
        // Keep the Java SDK's fixed rate even when a previous POST was slow.
        let mut interval = tokio::time::interval_at(first, DEFAULT_HEARTBEAT_INTERVAL);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = shutdown.cancelled() => break,
            }
            let state = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                state = registration.batch.lock() => state,
            };
            if shutdown.is_cancelled() {
                break;
            }
            let Some(batch) = state.as_ref().filter(|b| b.state == BatchState::Confirmed) else {
                continue;
            };
            let body = codec::encode_heartbeat(
                batch.topics.keys().map(String::as_str),
                &registration.url,
                &registration.group,
            );
            let result = registration
                .request(RequestCode::HEARTBEAT, &body)
                .await
                .map_err(RequestFailure::into_error);
            match result {
                Ok(()) => debug!(count = batch.topics.len(), "HTTP heartbeat ok"),
                Err(error) if retryable_heartbeat(&error) => {
                    warn!(%error, "HTTP heartbeat failed, retrying on next tick")
                }
                Err(error) => return Err(error),
            }
        }
        stop_on_failure.disarm();
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscription::DeliveryType;
    use std::time::Duration;

    #[cfg(feature = "http-server")]
    fn broadcast(topic: &str) -> Subscription {
        Subscription::new(topic).with_delivery_mode(DeliveryMode::Broadcast)
    }

    #[cfg(feature = "http-server")]
    mod outcomes {
        use super::*;
        use crate::config::{Endpoint, EndpointSet, HttpConfig, LoadBalance};
        use axum::response::{IntoResponse, Redirect, Response};
        use axum::{http::HeaderMap, routing::post, Form, Router};
        use tokio::sync::mpsc;

        const URL: &str = "http://127.0.0.1:9090/callback";
        const SUCCESS: &str = r#"{"retCode":0}"#;
        type Request = (i32, HashMap<String, String>);

        // Consume the full POST before signalling the test. None simulates a
        // Runtime which receives the request but never sends a response.
        async fn peer<const N: usize>(
            replies: [Option<Response>; N],
        ) -> (Endpoint, mpsc::UnboundedReceiver<Request>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint =
                Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
            let (tx, rx) = mpsc::unbounded_channel();
            let replies = Arc::new(Mutex::new(replies.into_iter()));
            let handler = move |headers: HeaderMap, Form(body): Form<HashMap<String, String>>| {
                let tx = tx.clone();
                let replies = replies.clone();
                async move {
                    let reply = replies
                        .lock()
                        .await
                        .next()
                        .unwrap_or_else(|| Some(SUCCESS.into_response()));
                    let code = headers["code"].to_str().unwrap().parse().unwrap();
                    tx.send((code, body)).unwrap();
                    match reply {
                        Some(response) => response,
                        None => std::future::pending().await,
                    }
                }
            };
            let app = Router::new()
                .route(uri::ROOT, post(handler.clone()))
                .route(uri::HEARTBEAT, post(handler));
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (endpoint, rx)
        }

        fn client(endpoints: impl IntoIterator<Item = Endpoint>) -> HttpClient {
            let config = HttpConfig::new(EndpointSet::new(endpoints).unwrap())
                .with_request_timeout(Duration::from_millis(500))
                .with_load_balance(LoadBalance::WeightedRoundRobin);
            HttpClient::new(config).unwrap()
        }

        fn registration(endpoints: impl IntoIterator<Item = Endpoint>) -> WebhookRegistration {
            client(endpoints)
                .webhook_registration("group", URL)
                .unwrap()
        }

        async fn advance_heartbeat(delay: Duration) {
            tokio::time::pause();
            tokio::time::advance(delay).await;
            tokio::time::resume();
        }

        #[tokio::test]
        async fn managed_heartbeat_rejection_stops_serving_and_preserves_remote_cleanup() {
            let (node, mut requests) = peer([
                Some(SUCCESS.into_response()),
                Some(r#"{"retCode":22,"retMsg":"forbidden"}"#.into_response()),
            ])
            .await;
            let consumer = client([node])
                .consumer(
                    "group",
                    crate::webhook::WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                    [Subscription::new("orders")],
                    |_| async { Ok(()) },
                )
                .await
                .unwrap();
            advance_heartbeat(DEFAULT_HEARTBEAT_INTERVAL).await;
            let result = tokio::time::timeout(Duration::from_secs(2), consumer.join())
                .await
                .unwrap();
            assert!(
                matches!(result, Err(Error::Server { code: 22, message }) if message == "forbidden")
            );
            assert!(matches!(
                consumer.subscribe_all([Subscription::new("orders")]).await,
                Err(Error::ChannelClosed(_))
            ));
            consumer.close().await.unwrap();
            for code in [
                RequestCode::SUBSCRIBE,
                RequestCode::HEARTBEAT,
                RequestCode::UNSUBSCRIBE,
            ] {
                assert_eq!(requests.try_recv().unwrap().0, code);
            }
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn http_heartbeats_follow_java_schedule_even_after_a_delayed_tick() {
            let (node, mut requests) = peer([]).await;
            let handle = registration([node]);
            handle
                .subscribe_all([Subscription::new("a")])
                .await
                .unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);

            advance_heartbeat(Duration::from_secs(20)).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(50), requests.recv())
                    .await
                    .is_err()
            );

            // Delay the 30-second tick until t=40. The next one is still due at t=60.
            let registration = handle.registration.batch.lock().await;
            advance_heartbeat(Duration::from_secs(20)).await;
            drop(registration);
            for _ in 0..2 {
                let (code, _) = tokio::time::timeout(Duration::from_secs(2), requests.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(code, RequestCode::HEARTBEAT);
                drop(handle.registration.batch.lock().await);
                advance_heartbeat(Duration::from_secs(20)).await;
            }
            handle.close().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
        }

        #[tokio::test]
        async fn transient_heartbeat_errors_retry_until_a_permanent_failure() {
            let (node, mut requests) = peer([
                Some(SUCCESS.into_response()),
                Some(axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()),
                Some(r#"{"retCode":1}"#.into_response()),
                Some(r#"{"retCode":7}"#.into_response()),
            ])
            .await;
            let handle = registration([node]);
            handle
                .subscribe_all([Subscription::new("a")])
                .await
                .unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            for _ in 0..3 {
                advance_heartbeat(DEFAULT_HEARTBEAT_INTERVAL).await;
                let (code, _) = tokio::time::timeout(Duration::from_secs(2), requests.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(code, RequestCode::HEARTBEAT);
                // The control lock is released after the heartbeat response.
                drop(handle.registration.batch.lock().await);
            }
            assert!(matches!(
                handle.close().await,
                Err(Error::Server { code: 7, .. })
            ));
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            handle.close().await.unwrap();
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn heartbeat_body_timeout_preserves_http_failure_and_retry_policy() {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

            for (status, retry) in [(403, false), (503, true), (200, true)] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let node =
                    Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
                let handle = registration([node]);
                // Keep the connection open after sending only part of the body.
                let (result, _connection) = tokio::join!(
                    handle.registration.request(RequestCode::HEARTBEAT, &[]),
                    async {
                        let (socket, _) = listener.accept().await.unwrap();
                        let mut stream = BufReader::new(socket);
                        let mut headers = String::new();
                        while !headers.ends_with("\r\n\r\n") {
                            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
                        }
                        let reply = format!("HTTP/1.1 {status} Test\r\nContent-Length: 4\r\n\r\nx");
                        stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
                        stream
                    }
                );
                let error = result.unwrap_err().into_error();
                assert_eq!(retryable_heartbeat(&error), retry, "{error:?}");
                if status == 200 {
                    assert!(matches!(error, Error::Timeout(_)));
                } else {
                    assert!(matches!(error, Error::Http { status: code, .. } if code == status));
                    let source = std::error::Error::source(&error)
                        .and_then(|source| source.downcast_ref::<reqwest::Error>())
                        .expect("retain the response body timeout");
                    assert!(source.is_timeout());
                }
            }
        }

        #[tokio::test]
        async fn timeout_reserves_the_batch_until_cleanup_is_confirmed() {
            let (node, mut requests) =
                peer([None, Some(r#"{"retCode":20}"#.into_response())]).await;
            let handle = registration([node]);
            let subscribe =
                || handle.subscribe_all([Subscription::new("a"), Subscription::new("b")]);
            assert!(matches!(subscribe().await, Err(Error::Timeout(_))));
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
            assert!(matches!(
                handle.close().await,
                Err(Error::Server { code: 20, .. })
            ));
            handle.close().await.unwrap();
            handle.close().await.unwrap();
            for _ in 0..2 {
                let (code, form) = requests.try_recv().unwrap();
                assert_eq!(code, RequestCode::UNSUBSCRIBE);
                assert_eq!(form["url"], URL);
                assert_eq!(form["consumerGroup"], "group");
                let mut topics: Vec<String> = serde_json::from_str(&form["topic"]).unwrap();
                topics.sort();
                assert_eq!(topics, ["a", "b"]);
            }
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn a_second_node_does_not_allow_changes_to_an_active_batch() {
            let (first, mut a) = peer([]).await;
            let (second, mut b) = peer([]).await;
            let handle = registration([first, second]);
            let orders = Subscription::new("orders");
            let payments = broadcast("payments");
            handle
                .subscribe_all([orders.clone(), payments.clone()])
                .await
                .unwrap();
            assert_eq!(a.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            handle
                .subscribe_all([payments, orders.clone()])
                .await
                .unwrap();
            for items in [
                vec![orders.clone()],
                vec![Subscription::new("receipts")],
                vec![orders.clone(), Subscription::new("receipts")],
                vec![orders, Subscription::new("payments")],
            ] {
                assert!(matches!(
                    handle.subscribe_all(items).await,
                    Err(Error::Unsupported(_))
                ));
            }
            handle.unsubscribe_all().await.unwrap();
            let (code, form) = a.try_recv().unwrap();
            assert_eq!(code, RequestCode::UNSUBSCRIBE);
            assert_eq!(form["url"], URL);
            let mut topics: Vec<String> = serde_json::from_str(&form["topic"]).unwrap();
            topics.sort();
            assert_eq!(topics, ["orders", "payments"]);
            handle.close().await.unwrap();
            assert!(a.try_recv().is_err());
            assert!(b.try_recv().is_err());
        }

        #[tokio::test]
        async fn resubscribe_replays_the_complete_batch_on_the_original_node() {
            let (first, mut a) = peer([]).await;
            let (second, mut b) = peer([]).await;
            let handle = registration([first, second]);
            let batch = [Subscription::new("orders"), broadcast("payments")];
            assert!(matches!(
                handle.resubscribe().await,
                Err(Error::InvalidArgument(_))
            ));
            handle.subscribe_all(batch.clone()).await.unwrap();
            assert_eq!(a.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            handle.resubscribe().await.unwrap();
            let (code, form) = a.try_recv().unwrap();
            assert_eq!(code, RequestCode::SUBSCRIBE);
            assert_eq!(form["url"], URL);
            assert_eq!(form["consumerGroup"], "group");
            let mut items: Vec<Subscription> = serde_json::from_str(&form["topic"]).unwrap();
            items.sort_by(|a, b| a.topic.cmp(&b.topic));
            assert_eq!(items, batch);
            handle.subscribe_all(batch).await.unwrap();
            handle.close().await.unwrap();
            assert!(matches!(
                handle.resubscribe().await,
                Err(Error::ChannelClosed(_))
            ));
            assert_eq!(a.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(a.try_recv().is_err());
            assert!(b.try_recv().is_err());
        }

        #[tokio::test]
        async fn rejected_resubscribe_can_be_retried_without_claiming_local_success() {
            let (node, mut requests) = peer([
                Some(SUCCESS.into_response()),
                Some(r#"{"retCode":7}"#.into_response()),
            ])
            .await;
            let handle = registration([node]);
            let subscribe = || handle.subscribe_all([Subscription::new("orders")]);
            subscribe().await.unwrap();
            assert!(matches!(
                handle.resubscribe().await,
                Err(Error::Server { code: 7, .. })
            ));
            assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
            handle.resubscribe().await.unwrap();
            subscribe().await.unwrap();
            handle.close().await.unwrap();
            for expected in [
                RequestCode::SUBSCRIBE,
                RequestCode::SUBSCRIBE,
                RequestCode::SUBSCRIBE,
                RequestCode::UNSUBSCRIBE,
            ] {
                assert_eq!(requests.try_recv().unwrap().0, expected);
            }
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn cancelled_resubscribe_reserves_the_batch_for_cleanup() {
            let (node, mut requests) = peer([Some(SUCCESS.into_response()), None]).await;
            let handle = registration([node]);
            let subscribe = || handle.subscribe_all([Subscription::new("orders")]);
            subscribe().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            tokio::select! {
                result = handle.resubscribe() => panic!("{result:?}"),
                request = requests.recv() => assert_eq!(request.unwrap().0, RequestCode::SUBSCRIBE),
            }
            assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
            assert!(matches!(
                handle.resubscribe().await,
                Err(Error::Unsupported(_))
            ));
            handle.close().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn uncertain_registration_blocks_a_new_batch_on_the_same_handle() {
            let (first, mut a) = peer([Some(r#"{"retCode":19}"#.into_response())]).await;
            let (second, mut b) = peer([]).await;
            let handle = registration([first, second]);
            assert!(matches!(
                handle.subscribe_all([Subscription::new("a")]).await,
                Err(Error::Server { code: 19, .. })
            ));
            assert!(matches!(
                handle.subscribe_all([Subscription::new("b")]).await,
                Err(Error::Unsupported(_))
            ));
            handle.close().await.unwrap();
            assert_eq!(a.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            assert_eq!(a.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(b.try_recv().is_err());
        }

        #[tokio::test]
        async fn cancelled_subscribe_pauses_only_its_own_heartbeat() {
            let (first, mut active) = peer([]).await;
            let (second, mut pending) = peer([None]).await;
            let client = client([first, second]);
            let active_url = "http://127.0.0.1:9998/active";
            let confirmed = client.webhook_registration("orders", active_url).unwrap();
            let cancelled = client.webhook_registration("payments", URL).unwrap();
            confirmed
                .subscribe_all([Subscription::new("orders")])
                .await
                .unwrap();
            assert_eq!(active.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            tokio::select! {
                result = cancelled.subscribe_all([Subscription::new("payments")]) => panic!("{result:?}"),
                request = pending.recv() => assert_eq!(request.unwrap().0, RequestCode::SUBSCRIBE),
            }
            assert!(matches!(
                cancelled
                    .subscribe_all([Subscription::new("payments")])
                    .await,
                Err(Error::Unsupported(_))
            ));
            advance_heartbeat(DEFAULT_HEARTBEAT_INTERVAL).await;
            let heartbeat = tokio::time::timeout(Duration::from_secs(2), active.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(heartbeat.0, RequestCode::HEARTBEAT);
            cancelled.close().await.unwrap();
            confirmed.close().await.unwrap();
            for (mut requests, url, topic) in
                [(pending, URL, "payments"), (active, active_url, "orders")]
            {
                let (code, form) = requests.try_recv().unwrap();
                assert_eq!(code, RequestCode::UNSUBSCRIBE);
                assert_eq!(form["topic"], serde_json::to_string(&[topic]).unwrap());
                assert_eq!(form["url"], url);
                assert!(requests.try_recv().is_err());
            }
        }

        #[tokio::test]
        async fn explicit_rejection_allows_a_retry_on_the_same_node() {
            let (node, mut requests) = peer([Some(r#"{"retCode":7}"#.into_response())]).await;
            let (other, mut unexpected) = peer([]).await;
            let handle = registration([node, other]);
            let subscribe = || handle.subscribe_all([Subscription::new("a")]);
            assert!(matches!(
                subscribe().await,
                Err(Error::Server { code: 7, .. })
            ));
            subscribe().await.unwrap();
            subscribe().await.unwrap();
            handle.close().await.unwrap();
            for expected in [
                RequestCode::SUBSCRIBE,
                RequestCode::SUBSCRIBE,
                RequestCode::UNSUBSCRIBE,
            ] {
                assert_eq!(requests.try_recv().unwrap().0, expected);
            }
            assert!(requests.try_recv().is_err());
            assert!(unexpected.try_recv().is_err());
        }

        #[tokio::test]
        async fn unsent_requests_do_not_leave_a_batch_to_clean_up() {
            // Hold a bound, non-listening socket so a connection cannot be established.
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let node = Endpoint::new("127.0.0.1", socket.local_addr().unwrap().port()).unwrap();
            let handle = registration([node]);
            for _ in 0..2 {
                let error = handle
                    .subscribe_all([Subscription::new("a")])
                    .await
                    .unwrap_err();
                assert!(matches!(error, Error::HttpTransport(_)));
                let source = std::error::Error::source(&error)
                    .and_then(|source| source.downcast_ref::<reqwest::Error>())
                    .expect("keep the failed HTTP request");
                assert!(source.is_connect());
            }
            handle.close().await.unwrap();
        }

        #[tokio::test]
        async fn redirect_does_not_replay_subscribe_on_another_node() {
            let (other, mut unexpected) = peer([]).await;
            let target = format!("http://{}/", other.authority());
            let (node, mut requests) =
                peer([Some(Redirect::temporary(&target).into_response())]).await;
            let handle = registration([node]);
            assert!(matches!(
                handle.subscribe_all([Subscription::new("a")]).await,
                Err(Error::Http { status: 307, .. })
            ));
            handle.close().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(unexpected.try_recv().is_err());
        }

        #[tokio::test]
        async fn mismatched_response_code_cannot_confirm_a_publish_or_reject_a_subscription() {
            let (node, mut requests) = peer([
                Some(([("code", "206")], SUCCESS).into_response()),
                Some(([("code", "104")], r#"{"retCode":7}"#).into_response()),
                Some(([("code", "207")], SUCCESS).into_response()),
            ])
            .await;
            let client = client([node]);
            let producer = client.producer("senders").unwrap();
            let message = crate::EventMeshMessage::new("orders", "created").unwrap();
            assert!(matches!(
                producer.publish(message).await,
                Err(Error::Protocol {
                    transport: "http",
                    ..
                })
            ));

            // A validation rejection for another command says nothing about
            // whether this registration took effect. Keep it for cleanup.
            let handle = client.webhook_registration("group", URL).unwrap();
            assert!(matches!(
                handle.subscribe_all([Subscription::new("orders")]).await,
                Err(Error::Protocol {
                    transport: "http",
                    ..
                })
            ));
            handle.close().await.unwrap();
            for code in [
                RequestCode::MSG_SEND_ASYNC,
                RequestCode::SUBSCRIBE,
                RequestCode::UNSUBSCRIBE,
            ] {
                assert_eq!(requests.try_recv().unwrap().0, code);
            }
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn invalid_response_and_post_mutation_error_retain_the_batch() {
            for (response, expected_code) in [
                ("{}", None),
                (r#"{"retCode":19}"#, Some(19)),
                (r#"{"retCode":999}"#, Some(999)),
            ] {
                let (node, mut requests) = peer([Some(response.into_response())]).await;
                let handle = registration([node]);
                let subscribe = || handle.subscribe_all([Subscription::new("a")]);
                let code = match subscribe().await.unwrap_err() {
                    Error::Protocol { .. } => None,
                    Error::Server { code, .. } => Some(code),
                    error => panic!("unexpected subscription error: {error}"),
                };
                assert_eq!(code, expected_code);
                assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
                handle.close().await.unwrap();
                assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
                assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
                assert!(requests.try_recv().is_err());
            }
        }

        #[tokio::test]
        async fn unsubscribe_all_allows_a_new_batch_on_the_same_callback() {
            let (node, mut requests) = peer([]).await;
            let handle = registration([node]);
            handle
                .subscribe_all([broadcast("orders"), Subscription::new("payments")])
                .await
                .unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            handle.unsubscribe_all().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(matches!(
                handle.unsubscribe_all().await,
                Err(Error::InvalidArgument(_))
            ));
            handle
                .subscribe_all([Subscription::new("returns")])
                .await
                .unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            handle.close().await.unwrap();
            let (code, form) = requests.try_recv().unwrap();
            assert_eq!(code, RequestCode::UNSUBSCRIBE);
            assert_eq!(form["topic"], r#"["returns"]"#);
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn cancelled_unsubscribe_cannot_appear_confirmed_on_resubscribe() {
            let (node, mut requests) = peer([Some(SUCCESS.into_response()), None]).await;
            let handle = registration([node]);
            let subscribe = || handle.subscribe_all([Subscription::new("a"), broadcast("b")]);
            subscribe().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            tokio::select! {
                result = handle.unsubscribe_all() => panic!("{result:?}"),
                request = requests.recv() => assert_eq!(request.unwrap().0, RequestCode::UNSUBSCRIBE),
            }
            assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
            handle.unsubscribe_all().await.unwrap();
            let (code, form) = requests.try_recv().unwrap();
            assert_eq!(code, RequestCode::UNSUBSCRIBE);
            let mut topics: Vec<String> = serde_json::from_str(&form["topic"]).unwrap();
            topics.sort();
            assert_eq!(topics, ["a", "b"]);
            subscribe().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            handle.close().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn cancelled_close_blocks_registration_and_keeps_cleanup_retryable() {
            let (node, mut requests) = peer([Some(SUCCESS.into_response()), None]).await;
            let handle = registration([node]);
            let orders = Subscription::new("orders");
            handle.subscribe_all([orders.clone()]).await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            tokio::select! {
                result = handle.close() => panic!("expected a pending unsubscribe, got {result:?}"),
                request = requests.recv() => assert_eq!(request.unwrap().0, RequestCode::UNSUBSCRIBE),
            }

            for result in [
                handle.subscribe_all([orders]).await,
                handle.resubscribe().await,
                handle.unsubscribe_all().await,
            ] {
                assert!(matches!(result, Err(Error::ChannelClosed(_))));
            }
            handle.close().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn permanent_heartbeat_failure_and_cleanup_retry_are_isolated() {
            use crate::model::HeartbeatItem;

            let (first, mut a) = peer([
                Some(SUCCESS.into_response()),
                Some(r#"{"retCode":22}"#.into_response()),
                Some(r#"{"retCode":20}"#.into_response()),
            ])
            .await;
            let (second, mut b) = peer([]).await;
            let client = client([first, second]);
            let other_url = "http://127.0.0.1:8081/other";
            let failed = client.webhook_registration("a", URL).unwrap();
            let healthy = client.webhook_registration("b", other_url).unwrap();
            for (handle, requests) in [(&failed, &mut a), (&healthy, &mut b)] {
                handle.subscribe_all([broadcast("orders")]).await.unwrap();
                let (code, form) = requests.try_recv().unwrap();
                assert_eq!(code, RequestCode::SUBSCRIBE);
                assert_eq!(form["url"], handle.webhook_url());
            }

            advance_heartbeat(DEFAULT_HEARTBEAT_INTERVAL).await;
            for (url, requests) in [(URL, &mut a), (other_url, &mut b)] {
                let (code, form) = tokio::time::timeout(Duration::from_secs(2), requests.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(code, RequestCode::HEARTBEAT);
                let items: Vec<HeartbeatItem> =
                    serde_json::from_str(&form["heartbeatEntities"]).unwrap();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].topic, "orders");
                assert_eq!(items[0].url, url);
            }
            let joined = failed.join().await;
            let result = crate::combine_cleanup_results(joined, failed.close().await);
            assert!(matches!(
                result,
                Err(Error::Cleanup { operation, shutdown })
                    if matches!(*operation, Error::Server { code: 22, .. })
                    && matches!(*shutdown, Error::Server { code: 20, .. })
            ));
            failed.close().await.unwrap();
            for _ in 0..2 {
                let (code, form) = a.try_recv().unwrap();
                assert_eq!(code, RequestCode::UNSUBSCRIBE);
                assert_eq!(form["url"], URL);
            }

            advance_heartbeat(DEFAULT_HEARTBEAT_INTERVAL).await;
            let (code, _) = tokio::time::timeout(Duration::from_secs(2), b.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(code, RequestCode::HEARTBEAT);
            healthy.close().await.unwrap();
            let (code, form) = b.try_recv().unwrap();
            assert_eq!(code, RequestCode::UNSUBSCRIBE);
            assert_eq!(form["url"], other_url);
            assert!(a.try_recv().is_err());
            assert!(b.try_recv().is_err());
        }
    }

    fn make_registration() -> WebhookRegistration {
        let endpoint = crate::config::Endpoint::new("127.0.0.1", 10_105).unwrap();
        HttpClient::new(crate::config::HttpConfig::new(endpoint))
            .unwrap()
            .webhook_registration("test-group", "http://localhost:9999/cb")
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
        let result = consumer.subscribe_all([item]).await;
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
        let result = consumer.subscribe_all(items).await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::Unsupported(_)));
    }

    #[tokio::test]
    async fn registration_rejects_empty_items() {
        let consumer = make_registration();
        let result = consumer.subscribe_all([]).await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), Error::InvalidArgument(_)));
    }

    #[tokio::test]
    async fn registration_rejects_duplicate_topics_within_one_batch() {
        let registration = make_registration();
        let result = registration
            .subscribe_all([Subscription::new("orders"), Subscription::new("orders")])
            .await;
        assert!(matches!(result, Err(Error::InvalidArgument(_))));
    }

    #[tokio::test]
    async fn registration_validates_topics_and_callback_urls() {
        let registration = make_registration();
        assert!(matches!(
            registration.subscribe_all([Subscription::new("")]).await,
            Err(Error::InvalidArgument(_))
        ));
        let endpoint = crate::config::Endpoint::new("127.0.0.1", 10_105).unwrap();
        let client = HttpClient::new(crate::config::HttpConfig::new(endpoint)).unwrap();
        assert!(matches!(
            client.webhook_registration("test-group", "/callback"),
            Err(Error::InvalidArgument(_))
        ));
    }
}
