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
        self.submit(&mut slot, Arc::new(topics), &items).await
    }

    /// Restore the complete batch after a confirmed loss of registration,
    /// for example after a Runtime restart. Heartbeats alone cannot restore it.
    /// Replaying a healthy registration can stop delivery for the entire group.
    ///
    /// A definitive rejection allows another attempt. An uncertain result
    /// requires cleanup with [`Self::unsubscribe_all`] or [`Self::close`].
    pub async fn resubscribe(&self) -> Result<()> {
        let mut slot = self.for_subscribe().await?;
        let batch = slot.as_mut().ok_or_else(not_registered)?;
        // The caller confirmed the loss even if encoding the replay fails.
        batch.state = BatchState::NeedsResubscribe;
        let topics = batch.topics.clone();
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
        let body = codec::encode_subscribe(items, &registration.url, &registration.group)?;
        // Only a replay has a prior batch to retain on definitive rejection.
        let replay = slot.is_some();
        // Record intent before yielding. Runtime may deliver callbacks before
        // the POST returns, even if the caller later cancels this future.
        #[cfg(feature = "http-server")]
        if let (false, Some(callback)) = (replay, &self.callback_topics) {
            callback.send_replace(topics.clone());
        }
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
        let body = codec::encode_unsubscribe(&topics, &registration.url, &registration.group)?;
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
            )?;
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
mod tests;
