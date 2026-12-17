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

use tokio::sync::{Mutex, MutexGuard};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::combine_cleanup_results;
use crate::common::status_code::RequestCode;
use crate::config::validate_group;
use crate::error::{Error, Result};
use crate::model::EventMeshProtocolType;
use crate::subscription::{DeliveryMode, Subscription};
use crate::transport::http::client::{HttpClient, RequestFailure, RuntimeEndpoint};
use crate::transport::http::codec::{self, uri};
use crate::transport::task::BackgroundTask;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const HEARTBEAT_INITIAL_DELAY: Duration = Duration::from_secs(10);

/// A second SUBSCRIBE for the same group on a Runtime node can stop
/// RocketMQ delivery for the whole group, even when Runtime returns success.
type Registrations = HashMap<RuntimeEndpoint, RegistrationBatch>;

type Topics = Arc<HashMap<String, DeliveryMode>>;

#[cfg(feature = "http-server")]
pub(crate) type CallbackTopics = tokio::sync::watch::Receiver<Topics>;

struct RegistrationBatch {
    url: String,
    topics: Topics,
    state: BatchState,
}

#[derive(PartialEq, Eq)]
enum BatchState {
    Confirmed,
    // The application reported a lost registration and the recovery attempt
    // did not reach Runtime or was rejected before it could take effect.
    NeedsResubscribe,
    // A mutation is outstanding or its outcome is unknown. Reserve the
    // endpoint for cleanup without refreshing or replaying this batch.
    Unconfirmed,
}

impl RegistrationBatch {
    fn unsubscribe_body(&self, group: &str) -> Vec<(String, String)> {
        let topics: Vec<_> = self.topics.keys().map(String::as_str).collect();
        codec::encode_unsubscribe(&topics, &self.url, group)
    }
}

/// Registration and heartbeat manager for application-owned webhook URLs.
#[must_use = "dropping the registration stops heartbeats without unregistering"]
pub struct WebhookRegistration {
    client: HttpClient,
    group: String,
    // Hold the lock through each remote operation and its local commit,
    // including heartbeats. No later snapshot can undo a confirmed removal.
    registrations: Arc<Mutex<Registrations>>,
    shutdown: CancellationToken,
    heartbeat_handle: Mutex<BackgroundTask<Result<()>>>,
    #[cfg(feature = "http-server")]
    callback_topics: Option<tokio::sync::watch::Sender<Topics>>,
}

impl WebhookRegistration {
    /// Create a registration role using the client's shared connection pool.
    pub(crate) fn new(
        client: HttpClient,
        group: String,
        lifecycle: CancellationToken,
    ) -> Result<Self> {
        validate_group("consumer", &group)?;
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
            Error::Config("HTTP consumer construction requires an active Tokio runtime".into())
        })?;
        let registrations = Arc::new(Mutex::new(Registrations::default()));
        // Graceful close must stop heartbeats before it stops serving callbacks.
        let shutdown = lifecycle.child_token();
        let heartbeat_handle = spawn_heartbeat(
            &runtime,
            client.clone(),
            group.clone(),
            registrations.clone(),
            shutdown.clone(),
            lifecycle,
        );
        Ok(Self {
            client,
            group,
            registrations,
            shutdown,
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat_handle)),
            #[cfg(feature = "http-server")]
            callback_topics: None,
        })
    }

    // A managed consumer owns one callback URL. Its handler must be able to
    // check the topic while the control lock is held across a Runtime POST.
    #[cfg(feature = "http-server")]
    pub(crate) fn watch_topics(&mut self) -> CallbackTopics {
        let (sender, receiver) = tokio::sync::watch::channel(Topics::default());
        self.callback_topics = Some(sender);
        receiver
    }

    async fn active(&self) -> Result<MutexGuard<'_, Registrations>> {
        let registrations = self.registrations.lock().await;
        if self.shutdown.is_cancelled() {
            return Err(Error::ChannelClosed("HTTP registration is closed".into()));
        }
        Ok(registrations)
    }

    async fn for_subscribe(&self) -> Result<MutexGuard<'_, Registrations>> {
        let registrations = self.active().await?;
        if registrations
            .values()
            .any(|batch| batch.state == BatchState::Unconfirmed)
        {
            return Err(Error::Unsupported(
                "HTTP registration is unconfirmed. Call unsubscribe_all() for the affected URL or close() before registering again".into(),
            ));
        }
        Ok(registrations)
    }

    /// Register all topics for one callback in a single HTTP request.
    ///
    /// Use an absolute HTTP(S) URL with a host reachable by Runtime. An
    /// explicit port must be in `1..=65535`. Invalid URLs return
    /// [`Error::InvalidArgument`] before registration.
    ///
    /// Supply distinct asynchronous topics. Each Runtime endpoint can accept
    /// one active batch per handle. A second registration on the same node can
    /// stop delivery for the entire group. Use a dedicated consumer group per
    /// handle, and list each Runtime node only once in the client configuration.
    ///
    /// Repeating the complete confirmed set of topics and modes for a URL
    /// succeeds locally, in any order. To change the set, first remove all
    /// registered batches with [`Self::unsubscribe_all`] for each URL.
    /// If the Runtime has lost a registration, use [`Self::resubscribe`].
    /// A different callback URL requires an unused endpoint and the same
    /// complete set of topics and delivery modes, including broadcast topics.
    /// Changing an existing batch or violating these constraints
    /// returns [`Error::Unsupported`] before sending any request. Heartbeats
    /// and cleanup use the accepting node.
    ///
    /// A timeout, cancellation, invalid response or Runtime error after submission
    /// may leave a registration in place. For example, Runtime can return code
    /// 19 after updating its records. The handle retains uncertain batches without
    /// sending heartbeats. Until resolved, further registration on this
    /// handle returns [`Error::Unsupported`]. Call [`Self::unsubscribe_all`] for
    /// the affected URL or [`Self::close`] for the entire handle.
    pub async fn subscribe_all(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        let items: Vec<_> = subscriptions.into_iter().collect();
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

        let mut registrations = self.for_subscribe().await?;
        if let Some(batch) = registrations.values().find(|batch| batch.url == url) {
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
        // RocketMQ tracks the subscription set per group, including the
        // separate broadcast group. A node with a different set can remove
        // another node's topics from the broker on its next heartbeat.
        if registrations.values().any(|batch| *batch.topics != topics) {
            return Err(Error::Unsupported(
                "all Runtime nodes in one HTTP consumer group must subscribe to the same topics and modes".into(),
            ));
        }
        let endpoint = self
            .client
            .registration_candidates()
            .find(|endpoint| !registrations.contains_key(endpoint))
            .ok_or_else(|| Error::Unsupported(
                "incremental HTTP registration can stop delivery; register topics together or use a separate consumer group".into(),
            ))?;
        let body = codec::encode_subscribe(&items, &url, &self.group);
        // Persist intent before yielding. Dropping this future releases the
        // lock but cannot undo an already submitted POST.
        let mut entry = registrations
            .entry(endpoint)
            .insert_entry(RegistrationBatch {
                url,
                topics: Arc::new(topics),
                state: BatchState::Unconfirmed,
            });
        // Runtime may deliver before the SUBSCRIBE response. An uncertain
        // registration stays eligible until its removal is confirmed.
        #[cfg(feature = "http-server")]
        if let Some(callback) = &self.callback_topics {
            callback.send_replace(entry.get().topics.clone());
        }
        match control_request(&self.client, entry.key(), RequestCode::SUBSCRIBE, &body).await {
            Ok(()) => {
                entry.get_mut().state = BatchState::Confirmed;
                Ok(())
            }
            Err(RequestFailure::Unchanged(error)) => {
                entry.remove();
                self.clear_callback_topics();
                Err(error)
            }
            Err(RequestFailure::Unconfirmed(error)) => Err(error),
        }
    }

    /// Restore the full batch for one callback on its original Runtime node.
    ///
    /// Call only after confirming that the node lost this registration, for
    /// example after a Runtime restart. Heartbeats alone do not restore lost
    /// subscriptions. Replaying a healthy registration can stop delivery for
    /// the entire group. Other callback URLs are left untouched.
    ///
    /// An unknown callback returns [`Error::InvalidArgument`]. If the request
    /// fails before changing Runtime state, call this method again to retry.
    /// A cancellation in flight or an uncertain result blocks further
    /// registration until cleanup with [`Self::unsubscribe_all`] or [`Self::close`].
    /// Only confirmed batches receive heartbeats.
    pub async fn resubscribe(&self, webhook_url: &str) -> Result<()> {
        let mut registrations = self.for_subscribe().await?;
        let (endpoint, batch) = registrations
            .iter_mut()
            .find(|(_, batch)| batch.url == webhook_url)
            .ok_or_else(|| Error::InvalidArgument("webhook URL is not registered".into()))?;
        let items: Vec<_> = batch
            .topics
            .iter()
            .map(|(topic, &mode)| Subscription::new(topic).with_delivery_mode(mode))
            .collect();
        let body = codec::encode_subscribe(&items, &batch.url, &self.group);
        batch.state = BatchState::Unconfirmed;
        match control_request(&self.client, endpoint, RequestCode::SUBSCRIBE, &body).await {
            Ok(()) => {
                batch.state = BatchState::Confirmed;
                Ok(())
            }
            Err(RequestFailure::Unchanged(error)) => {
                batch.state = BatchState::NeedsResubscribe;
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
    /// the underlying error. Call [`Self::close`] to unregister tracked batches.
    ///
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

    /// Remove the entire batch for one callback on its original Runtime node.
    ///
    /// Use the original URL supplied to [`Self::subscribe_all`]. An unknown URL
    /// returns [`Error::InvalidArgument`]. Runtime can drop a whole group when
    /// the last callback for a single topic is removed, so this always sends
    /// every topic registered for the URL.
    ///
    /// The handle remains open for new registrations and continues sending
    /// heartbeats for other confirmed batches. An uncertain result pauses
    /// heartbeats for this URL. Retry removal or call [`Self::close`] to stop
    /// the handle and clean up all its registrations.
    pub async fn unsubscribe_all(&self, webhook_url: &str) -> Result<()> {
        let mut registrations = self.active().await?;
        let (endpoint, batch) = registrations
            .iter_mut()
            .find(|(_, batch)| batch.url == webhook_url)
            .ok_or_else(|| Error::InvalidArgument("webhook URL is not registered".into()))?;
        let endpoint = endpoint.clone();
        let body = batch.unsubscribe_body(&self.group);
        let previous = std::mem::replace(&mut batch.state, BatchState::Unconfirmed);
        match control_request(&self.client, &endpoint, RequestCode::UNSUBSCRIBE, &body).await {
            Ok(()) => {
                registrations.remove(&endpoint);
                self.clear_callback_topics();
                Ok(())
            }
            Err(RequestFailure::Unchanged(error)) => {
                batch.state = previous;
                Err(error)
            }
            Err(RequestFailure::Unconfirmed(error)) => Err(error),
        }
    }

    /// Drain a submitted heartbeat, stop scheduling, unregister, and join.
    ///
    /// Subscription changes are rejected once closing begins. Failed remote
    /// unregisters remain tracked and can be retried by calling `close` again.
    /// Cleanup includes unconfirmed batches. Success confirms the unregister
    /// responses only. A delayed registration can still arrive afterwards.
    pub async fn close(&self) -> Result<()> {
        let unregister_result = self.stop_and_unregister().await;
        let join_result = self.join().await;
        combine_cleanup_results(unregister_result, join_result)
    }

    /// Quiesce heartbeats before the final remote unregister. This lock waits
    /// for any submitted heartbeat to complete; cancelling a request would not
    /// undo its remote side effect. Failed registrations remain retryable by a
    /// subsequent close, while new subscriptions are rejected once closing starts.
    pub(crate) async fn stop_and_unregister(&self) -> Result<()> {
        let mut registrations = self.registrations.lock().await;
        self.shutdown();
        let endpoints: Vec<_> = registrations.keys().cloned().collect();
        let mut first_error = None;
        for endpoint in endpoints {
            let body = registrations[&endpoint].unsubscribe_body(&self.group);
            match control_request(&self.client, &endpoint, RequestCode::UNSUBSCRIBE, &body).await {
                Ok(_) => {
                    registrations.remove(&endpoint);
                    self.clear_callback_topics();
                }
                Err(error) if first_error.is_none() => first_error = Some(error.into_error()),
                Err(_) => {}
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn clear_callback_topics(&self) {
        #[cfg(feature = "http-server")]
        if let Some(callback) = &self.callback_topics {
            callback.send_replace(Topics::default());
        }
    }
}

impl Drop for WebhookRegistration {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn control_request(
    client: &HttpClient,
    endpoint: &RuntimeEndpoint,
    code: i32,
    body: &[(String, String)],
) -> std::result::Result<(), RequestFailure> {
    let config = client.config();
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
    let text = client
        .post_form_to(endpoint, path, body, &headers, config.request_timeout())
        .await?;
    codec::parse_response(&text)
        .and_then(|response| response.ensure_success("HTTP control operation failed"))
        .map_err(|error| match error {
            // EventMeshRetCode: overload, invalid request code, header/body
            // validation, processor rejection and ACL checks precede mutation.
            // SubscribeProcessor can return 19 after updating the subscription,
            // and UnSubscribeProcessor can likewise return 20 after removal.
            Error::Server {
                code: 1 | 2 | 6 | 7 | 10 | 22,
                ..
            } => RequestFailure::Unchanged(error),
            _ => RequestFailure::Unconfirmed(error),
        })
}

fn retryable_heartbeat(error: &Error) -> bool {
    match error {
        Error::Timeout(_) | Error::HttpTransport(_) | Error::Io(_) => true,
        Error::Http { status, source, .. } => {
            matches!(status, 408 | 425 | 429 | 500..=599) || (*status < 300 && source.is_some())
        }
        // Runtime overload, stopping, executor rejection, internal failure,
        // heartbeat failure and rate limiting. Invalid requests and ACL
        // rejections require intervention.
        Error::Server { code, .. } => matches!(code, 1 | 9 | 10 | 18 | 21 | 23),
        _ => false,
    }
}

fn spawn_heartbeat(
    runtime: &tokio::runtime::Handle,
    client: HttpClient,
    group: String,
    registrations: Arc<Mutex<Registrations>>,
    shutdown: CancellationToken,
    lifecycle: CancellationToken,
) -> JoinHandle<Result<()>> {
    // A fatal error or panic must wake a managed consumer waiting for
    // axum to exit. Normal close keeps serving until unregister finishes.
    let stop_on_failure = lifecycle.drop_guard();
    runtime.spawn(async move {
        let mut delay = HEARTBEAT_INITIAL_DELAY;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = shutdown.cancelled() => break,
            }
            delay = HEARTBEAT_INTERVAL;
            let state = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                state = registrations.lock() => state,
            };
            if shutdown.is_cancelled() {
                break;
            }
            // A slow node must not delay heartbeats to other nodes. Keep the
            // registration lock until all submitted requests have completed.
            let mut requests = JoinSet::new();
            for (endpoint, batch) in state.iter() {
                if batch.state != BatchState::Confirmed {
                    continue;
                }
                let body = codec::encode_heartbeat(
                    batch.topics.keys().map(String::as_str),
                    &batch.url,
                    &group,
                );
                let client = client.clone();
                let endpoint = endpoint.clone();
                let count = batch.topics.len();
                requests.spawn(async move {
                    let result = control_request(&client, &endpoint, RequestCode::HEARTBEAT, &body)
                        .await
                        .map_err(RequestFailure::into_error);
                    match result {
                        Ok(()) => debug!(?endpoint, count, "HTTP heartbeat ok"),
                        Err(error) if retryable_heartbeat(&error) => {
                            warn!(?endpoint, %error, "HTTP heartbeat failed, retrying on next tick")
                        }
                        Err(error) => return Err(error),
                    }
                    Ok(())
                });
            }
            // Drain every submitted POST before reporting a failed node.
            if let Some(error) = requests.join_all().await.into_iter().find_map(Result::err) {
                drop(stop_on_failure);
                return Err(error);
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
            client(endpoints).webhook_registration("group").unwrap()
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
            advance_heartbeat(HEARTBEAT_INITIAL_DELAY).await;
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
                .subscribe_all([Subscription::new("a")], URL)
                .await
                .unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            for delay in [
                HEARTBEAT_INITIAL_DELAY,
                HEARTBEAT_INTERVAL,
                HEARTBEAT_INTERVAL,
            ] {
                advance_heartbeat(delay).await;
                let (code, _) = tokio::time::timeout(Duration::from_secs(2), requests.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(code, RequestCode::HEARTBEAT);
                // The control lock is released after the heartbeat response.
                drop(handle.registrations.lock().await);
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
                let client = client([node]);
                let endpoint = client.registration_candidates().next().unwrap();
                // Keep the connection open after sending only part of the body.
                let (result, _connection) = tokio::join!(
                    control_request(&client, &endpoint, RequestCode::HEARTBEAT, &[]),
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
                || handle.subscribe_all([Subscription::new("a"), Subscription::new("b")], URL);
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
        async fn topics_and_modes_must_match_across_runtime_nodes_and_callback_urls() {
            let (first, mut a) = peer([]).await;
            let (second, mut b) = peer([]).await;
            let handle = registration([first, second]);
            let other_url = "http://127.0.0.1:9999/other";
            let orders = Subscription::new("orders");
            let payments = broadcast("payments");
            handle
                .subscribe_all([orders.clone(), payments.clone()], URL)
                .await
                .unwrap();
            assert_eq!(a.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            handle
                .subscribe_all([payments.clone(), orders.clone()], URL)
                .await
                .unwrap();
            for (items, url) in [
                (vec![orders.clone()], URL),
                (vec![Subscription::new("receipts")], URL),
                (vec![orders.clone(), Subscription::new("receipts")], URL),
                (vec![orders.clone()], other_url),
                (
                    vec![orders.clone(), Subscription::new("payments")],
                    other_url,
                ),
                (vec![orders.clone(), broadcast("notifications")], other_url),
                (vec![Subscription::new("shipments")], other_url),
            ] {
                assert!(matches!(
                    handle.subscribe_all(items, url).await,
                    Err(Error::Unsupported(_))
                ));
            }
            assert!(a.try_recv().is_err());
            assert!(b.try_recv().is_err());

            handle
                .subscribe_all([payments, orders], other_url)
                .await
                .unwrap();
            let (code, form) = b.try_recv().unwrap();
            assert_eq!(code, RequestCode::SUBSCRIBE);
            assert_eq!(form["url"], other_url);
            handle.unsubscribe_all(URL).await.unwrap();
            let (code, form) = a.try_recv().unwrap();
            assert_eq!(code, RequestCode::UNSUBSCRIBE);
            assert_eq!(form["url"], URL);
            let mut topics: Vec<String> = serde_json::from_str(&form["topic"]).unwrap();
            topics.sort();
            assert_eq!(topics, ["orders", "payments"]);
            assert!(b.try_recv().is_err());
            // The other node still has the original batch.
            assert!(matches!(
                handle
                    .subscribe_all([Subscription::new("receipts")], URL)
                    .await,
                Err(Error::Unsupported(_))
            ));
            handle.close().await.unwrap();
            assert!(a.try_recv().is_err());
            assert_eq!(b.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
        }

        #[tokio::test]
        async fn resubscribe_replays_only_the_selected_callbacks_complete_batch() {
            let (first, mut a) = peer([]).await;
            let (second, mut b) = peer([]).await;
            let handle = registration([first, second]);
            let other_url = "http://127.0.0.1:9999/other";
            let batch = [Subscription::new("orders"), broadcast("payments")];
            assert!(matches!(
                handle.resubscribe(URL).await,
                Err(Error::InvalidArgument(_))
            ));
            handle.subscribe_all(batch.clone(), URL).await.unwrap();
            handle
                .subscribe_all(batch.clone(), other_url)
                .await
                .unwrap();
            assert_eq!(a.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            assert_eq!(b.try_recv().unwrap().0, RequestCode::SUBSCRIBE);

            handle.resubscribe(other_url).await.unwrap();
            let (code, form) = b.try_recv().unwrap();
            assert_eq!(code, RequestCode::SUBSCRIBE);
            assert_eq!(form["url"], other_url);
            assert_eq!(form["consumerGroup"], "group");
            let mut items: Vec<Subscription> = serde_json::from_str(&form["topic"]).unwrap();
            items.sort_by(|a, b| a.topic.cmp(&b.topic));
            assert_eq!(items, batch);
            handle.subscribe_all(batch, other_url).await.unwrap();
            handle.close().await.unwrap();
            assert!(matches!(
                handle.resubscribe(other_url).await,
                Err(Error::ChannelClosed(_))
            ));
            for mut requests in [a, b] {
                assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
                assert!(requests.try_recv().is_err());
            }
        }

        #[tokio::test]
        async fn rejected_resubscribe_can_be_retried_without_claiming_local_success() {
            let (node, mut requests) = peer([
                Some(SUCCESS.into_response()),
                Some(r#"{"retCode":7}"#.into_response()),
            ])
            .await;
            let handle = registration([node]);
            let subscribe = || handle.subscribe_all([Subscription::new("orders")], URL);
            subscribe().await.unwrap();
            assert!(matches!(
                handle.resubscribe(URL).await,
                Err(Error::Server { code: 7, .. })
            ));
            assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
            handle.resubscribe(URL).await.unwrap();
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
            let subscribe = || handle.subscribe_all([Subscription::new("orders")], URL);
            subscribe().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            tokio::select! {
                result = handle.resubscribe(URL) => panic!("{result:?}"),
                request = requests.recv() => assert_eq!(request.unwrap().0, RequestCode::SUBSCRIBE),
            }
            assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
            assert!(matches!(
                handle.resubscribe(URL).await,
                Err(Error::Unsupported(_))
            ));
            handle.close().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn uncertain_registration_also_reserves_the_group() {
            let (first, mut a) = peer([Some(r#"{"retCode":19}"#.into_response())]).await;
            let (second, mut b) = peer([]).await;
            let handle = registration([first, second]);
            assert!(matches!(
                handle.subscribe_all([Subscription::new("a")], URL).await,
                Err(Error::Server { code: 19, .. })
            ));
            assert!(matches!(
                handle.subscribe_all([Subscription::new("b")], URL).await,
                Err(Error::Unsupported(_))
            ));
            handle.close().await.unwrap();
            assert_eq!(a.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            assert_eq!(a.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(b.try_recv().is_err());
        }

        #[tokio::test]
        async fn cancelled_subscribe_blocks_duplicate_routes_and_skips_heartbeat() {
            let (first, mut active) = peer([]).await;
            let (second, mut pending) = peer([None]).await;
            let handle = registration([first, second]);
            let active_url = "http://127.0.0.1:9998/active";
            handle
                .subscribe_all([Subscription::new("a")], active_url)
                .await
                .unwrap();
            assert_eq!(active.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            tokio::select! {
                result = handle.subscribe_all([Subscription::new("a")], URL) => panic!("{result:?}"),
                request = pending.recv() => assert_eq!(request.unwrap().0, RequestCode::SUBSCRIBE),
            }
            for url in [URL, "http://127.0.0.1:9999/new"] {
                assert!(matches!(
                    handle.subscribe_all([Subscription::new("a")], url).await,
                    Err(Error::Unsupported(_))
                ));
            }
            advance_heartbeat(HEARTBEAT_INITIAL_DELAY).await;
            let heartbeat = tokio::time::timeout(Duration::from_secs(2), active.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(heartbeat.0, RequestCode::HEARTBEAT);
            handle.close().await.unwrap();
            for (mut requests, url) in [(pending, URL), (active, active_url)] {
                let (code, form) = requests.try_recv().unwrap();
                assert_eq!(code, RequestCode::UNSUBSCRIBE);
                assert_eq!(form["topic"], r#"["a"]"#);
                assert_eq!(form["url"], url);
                assert!(requests.try_recv().is_err());
            }
        }

        #[tokio::test]
        async fn explicit_rejection_frees_the_node_for_a_confirmed_retry() {
            let (node, mut requests) = peer([Some(r#"{"retCode":7}"#.into_response())]).await;
            let handle = registration([node]);
            let subscribe = || handle.subscribe_all([Subscription::new("a")], URL);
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
        }

        #[tokio::test]
        async fn unsent_requests_do_not_reserve_a_node() {
            // Hold a bound, non-listening socket so a connection cannot be established.
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let node = Endpoint::new("127.0.0.1", socket.local_addr().unwrap().port()).unwrap();
            let handle = registration([node]);
            for _ in 0..2 {
                let error = handle
                    .subscribe_all([Subscription::new("a")], URL)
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
                handle.subscribe_all([Subscription::new("a")], URL).await,
                Err(Error::Http { status: 307, .. })
            ));
            handle.close().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(unexpected.try_recv().is_err());
        }

        #[tokio::test]
        async fn invalid_response_and_post_mutation_error_retain_the_batch() {
            for response in [r#"{}"#, r#"{"retCode":19}"#, r#"{"retCode":999}"#] {
                let (node, mut requests) = peer([Some(response.into_response())]).await;
                let handle = registration([node]);
                let subscribe = || handle.subscribe_all([Subscription::new("a")], URL);
                assert!(matches!(
                    subscribe().await,
                    Err(Error::Codec(_) | Error::Server { .. })
                ));
                assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
                handle.close().await.unwrap();
                assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
                assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
                assert!(requests.try_recv().is_err());
            }
        }

        #[tokio::test]
        async fn unsubscribe_all_requires_the_registered_url_and_allows_a_new_batch() {
            let (node, mut requests) = peer([]).await;
            let handle = registration([node]);
            handle
                .subscribe_all([broadcast("orders"), Subscription::new("payments")], URL)
                .await
                .unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            assert!(matches!(
                handle.unsubscribe_all("http://127.0.0.1:9090/other").await,
                Err(Error::InvalidArgument(_))
            ));
            assert!(requests.try_recv().is_err());
            handle.unsubscribe_all(URL).await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(matches!(
                handle.unsubscribe_all(URL).await,
                Err(Error::InvalidArgument(_))
            ));
            handle
                .subscribe_all([Subscription::new("returns")], URL)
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
            let subscribe = || handle.subscribe_all([Subscription::new("a"), broadcast("b")], URL);
            subscribe().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            tokio::select! {
                result = handle.unsubscribe_all(URL) => panic!("{result:?}"),
                request = requests.recv() => assert_eq!(request.unwrap().0, RequestCode::UNSUBSCRIBE),
            }
            assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
            handle.unsubscribe_all(URL).await.unwrap();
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
        async fn cancelled_close_keeps_registrations_closed_and_cleanup_retryable() {
            let (node, mut requests) = peer([Some(SUCCESS.into_response()), None]).await;
            let handle = registration([node]);
            let orders = Subscription::new("orders");
            handle.subscribe_all([orders.clone()], URL).await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::SUBSCRIBE);
            tokio::select! {
                result = handle.close() => panic!("expected a pending unsubscribe, got {result:?}"),
                request = requests.recv() => assert_eq!(request.unwrap().0, RequestCode::UNSUBSCRIBE),
            }

            for result in [
                handle.subscribe_all([orders], URL).await,
                handle.resubscribe(URL).await,
                handle.unsubscribe_all(URL).await,
            ] {
                assert!(matches!(result, Err(Error::ChannelClosed(_))));
            }
            handle.close().await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, RequestCode::UNSUBSCRIBE);
            assert!(requests.try_recv().is_err());
        }

        #[tokio::test]
        async fn heartbeat_unsubscribe_and_close_retry_use_the_registering_node() {
            use crate::model::HeartbeatItem;

            let (first, mut a) = peer([]).await;
            let (second, mut b) = peer([
                Some(SUCCESS.into_response()),
                Some(SUCCESS.into_response()),
                Some(r#"{"retCode":17}"#.into_response()),
            ])
            .await;
            // The first two weighted picks both return A. Registration must
            // still find the unused node B for the second callback.
            let handle = registration([first.with_weight(3).unwrap(), second]);
            let other_url = "http://127.0.0.1:8081/other";
            for (url, requests) in [(URL, &mut a), (other_url, &mut b)] {
                handle
                    .subscribe_all([broadcast("orders")], url)
                    .await
                    .unwrap();
                let (code, form) = requests.try_recv().unwrap();
                assert_eq!(code, RequestCode::SUBSCRIBE);
                assert_eq!(form["url"], url);
                assert_eq!(
                    serde_json::from_str::<Vec<Subscription>>(&form["topic"]).unwrap(),
                    [broadcast("orders")]
                );
            }

            advance_heartbeat(HEARTBEAT_INITIAL_DELAY).await;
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

            let check_unsubscribe = |(code, form): Request, url: &str| {
                assert_eq!(code, RequestCode::UNSUBSCRIBE);
                assert_eq!(form["url"], url);
                assert_eq!(form["topic"], r#"["orders"]"#);
            };
            handle.unsubscribe_all(URL).await.unwrap();
            check_unsubscribe(a.try_recv().unwrap(), URL);
            handle
                .subscribe_all([broadcast("orders")], URL)
                .await
                .unwrap();
            assert_eq!(a.try_recv().unwrap().0, RequestCode::SUBSCRIBE);

            assert!(matches!(
                handle.close().await,
                Err(Error::Server { code: 17, .. })
            ));
            check_unsubscribe(a.try_recv().unwrap(), URL);
            check_unsubscribe(b.try_recv().unwrap(), other_url);
            handle.close().await.unwrap();
            check_unsubscribe(b.try_recv().unwrap(), other_url);
            assert!(a.try_recv().is_err());
            assert!(b.try_recv().is_err());
        }
    }

    fn make_registration() -> WebhookRegistration {
        let endpoint = crate::config::Endpoint::new("127.0.0.1", 10_105).unwrap();
        HttpClient::new(crate::config::HttpConfig::new(endpoint))
            .unwrap()
            .webhook_registration("test-group")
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
        let result = consumer
            .subscribe_all([item], "http://localhost:9999/cb")
            .await;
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
                registration
                    .subscribe_all([Subscription::new(topic)], url)
                    .await,
                Err(Error::InvalidArgument(_))
            ));
            assert!(matches!(
                registration.unsubscribe_all(url).await,
                Err(Error::InvalidArgument(_))
            ));
        }
    }
}
