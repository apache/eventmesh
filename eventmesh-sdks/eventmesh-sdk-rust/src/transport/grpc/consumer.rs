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

//! gRPC consumer — stream and webhook modes.
//!
//! Two consumer types are provided:
//!
//! - [`GrpcStreamConsumer`] — opens a bidirectional gRPC stream and
//!   dispatches delivered messages to a user-supplied [`MessageHandler`].
//!   The stream, receive loop, and heartbeat all run as background tasks.
//! - [`GrpcWebhookConsumer`] — a lightweight RPC-only client that registers
//!   webhook URLs with the runtime (the runtime POSTs delivered messages to
//!   the URL over HTTP).  No listener, no receive loop.
//!
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, Mutex};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::common::constants::SDK_STREAM_URL;
use crate::config::{ConsumerOptions, GrpcConfig, GrpcConsumerOptions};
use crate::error::{Error, Result};
use crate::grpc::GrpcChannel;
use crate::message::Message;
#[cfg(test)]
use crate::model::EventMeshMessage;
use crate::model::{EventMeshProtocolType, PublishResponse};
use crate::proto_gen::PbCloudEvent;
use crate::subscription::Subscription;
use crate::transport::grpc::client::ChannelClient;
use crate::transport::grpc::codec;
use crate::transport::grpc::heartbeat;
use crate::transport::grpc::subscription::{
    StreamTx, SubscriptionEntry, SubscriptionState, Subscriptions,
};
use crate::transport::task::BackgroundTask;
use crate::MessageHandler;

const DEFAULT_REPLY_PRODUCER_GROUP: &str = "DefaultProducerGroup";

fn encode_message(
    message: &Message,
    config: &GrpcConfig,
    producer_group: &str,
) -> Result<PbCloudEvent> {
    match message {
        Message::EventMesh(message) => {
            codec::from_event_mesh_message(message, config, producer_group)
        }
        #[cfg(feature = "cloud_events")]
        Message::CloudEvent(event) => codec::from_cloudevent(event, config, producer_group),
    }
}

// ---------------------------------------------------------------------------
// GrpcStreamConsumer
// ---------------------------------------------------------------------------

/// gRPC stream consumer.
///
/// Opens a bidirectional gRPC stream, dispatches delivered messages to the
/// listener, and maintains a background heartbeat.  The stream, receive loop,
/// and heartbeat all run as background tokio tasks that are stopped when the
/// consumer is dropped or explicitly via [`shutdown`](Self::shutdown) /
/// [`join`](Self::join).
///
/// [`GrpcConsumerOptions::with_max_concurrent_handlers`] bounds the number of
/// messages dispatched to the listener at once. The default is one, preserving
/// the Java SDK's serial / in-order-reply semantics. Larger values allow
/// concurrent handling and can reorder replies; each reply remains
/// self-correlating through its request attributes.
///
/// Subscribe requests use the open stream. Unsubscribing ends the stream.
/// Use separate consumers for topics that need independent lifecycles.
///
/// # Example
///
/// ```no_run
/// # use eventmesh::{
/// #     config::{Endpoint, GrpcConfig, GrpcConsumerOptions},
/// #     GrpcChannel, GrpcStreamConsumer, Message, MessageHandler, Subscription,
/// # };
/// # struct MyListener;
/// # impl MessageHandler for MyListener {
/// #     async fn handle(&self, _: Message) -> eventmesh::Result<Option<Message>> { Ok(None) }
/// # }
/// # #[tokio::main]
/// # async fn main() -> eventmesh::Result<()> {
/// let channel = GrpcChannel::connect(
///     GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?),
/// ).await?;
/// let consumer = GrpcStreamConsumer::open(
///     channel,
///     GrpcConsumerOptions::new("consumer-group"),
///     [Subscription::new("t")],
///     MyListener,
/// ).await?;
/// consumer.join().await?;
/// # Ok(())
/// # }
/// ```
pub struct GrpcStreamConsumer {
    client: ChannelClient,
    config: GrpcConfig,
    options: GrpcConsumerOptions,
    subscriptions: Subscriptions,
    shutdown: CancellationToken,
    heartbeat_handle: Mutex<BackgroundTask<()>>,
    stream_tx: StreamTx,
    driver_handle: Mutex<BackgroundTask<Result<()>>>,
}

impl GrpcStreamConsumer {
    /// Open a bidirectional subscription stream over `channel`.
    ///
    /// At least one initial subscription is required. Additional subscriptions
    /// can be added with [`subscribe`](Self::subscribe). Both current-thread and
    /// multi-thread Tokio runtimes are supported; keep the channel's runtime
    /// running to drive the stream and its background tasks. Establishment
    /// waits at most 15 seconds for the server's response headers.
    ///
    /// Opening the stream does not await subscription acceptance. If the
    /// driver receives a rejection, [`join`](Self::join) reports
    /// [`Error::Server`](crate::Error::Server).
    pub async fn open<H: MessageHandler>(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<Self> {
        options.validate()?;
        let (client, config) = channel.into_parts();
        let items: Vec<_> = subscriptions.into_iter().collect();
        if items.is_empty() {
            return Err(Error::InvalidArgument(
                "subscription items must not be empty".into(),
            ));
        }
        for item in &items {
            item.validate()?;
        }

        let shutdown = CancellationToken::new();
        let subscriptions = Arc::new(Mutex::new(SubscriptionState::new(shutdown.clone())));
        let stream_tx: StreamTx = Arc::new(Mutex::new(None));
        let listener = Arc::new(handler);

        // Build the subscription event (first stream message).
        let event = codec::build_subscription_event(
            &config,
            options.consumer().group(),
            EventMeshProtocolType::EventMeshMessage,
            None,
            &items,
        )?;

        // Eagerly open the stream.
        let (reply_tx, stream) = client.subscribe_stream(event).await?;

        // Register the stream sender so heartbeat resubscribe can re-use it.
        {
            *stream_tx.lock().await = Some(reply_tx.clone());
        }

        // Record the initial subscription.
        {
            let mut guard = subscriptions.lock().await;
            for item in &items {
                guard.entries.insert(
                    (item.topic.clone(), SDK_STREAM_URL.to_string()),
                    SubscriptionEntry {
                        item: item.clone(),
                        url: SDK_STREAM_URL.to_string(),
                    },
                );
            }
        }

        // Spawn heartbeat.
        let heartbeat_handle = heartbeat::spawn(
            client.clone(),
            config.clone(),
            options.consumer().clone(),
            Arc::clone(&subscriptions),
            Arc::clone(&stream_tx),
            shutdown.clone(),
        );

        // Spawn the receive-loop driver.
        let driver_handle = spawn_stream_driver(
            stream,
            reply_tx,
            listener,
            config.clone(),
            options.max_concurrent_handlers(),
            stream_tx.clone(),
            shutdown.clone(),
        );

        Ok(Self {
            client,
            config,
            options,
            subscriptions,
            shutdown,
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat_handle)),
            stream_tx,
            driver_handle: Mutex::new(BackgroundTask::new(driver_handle)),
        })
    }

    /// Add a subscription to the active stream.
    ///
    /// Success means the request was queued, not that the Runtime accepted it.
    /// As with [`open`](Self::open), [`join`](Self::join) reports Runtime
    /// rejections. A closed or backpressured stream returns an error here.
    pub async fn subscribe(&self, subscription: Subscription) -> Result<()> {
        subscription.validate()?;
        let items = vec![subscription];
        let event = codec::build_subscription_event(
            &self.config,
            self.options.consumer().group(),
            EventMeshProtocolType::EventMeshMessage,
            None,
            &items,
        )?;
        let mut sub_guard = self.subscriptions.lock().await;
        sub_guard.ensure_open()?;
        match heartbeat::stream_sender(&self.stream_tx).await {
            Some(tx) => {
                // StreamTx is unlocked before waiting for channel capacity,
                // so teardown can close it. The subscription control lock
                // stays held to serialize this commit with heartbeat replay.
                match heartbeat::await_with_timeout_or_shutdown(
                    &self.shutdown,
                    self.config.request_timeout(),
                    tx.reserve(),
                )
                .await
                {
                    heartbeat::OperationOutcome::Completed(Ok(permit)) => {
                        permit.send(event);
                        for item in &items {
                            sub_guard.entries.insert(
                                (item.topic.clone(), SDK_STREAM_URL.to_string()),
                                SubscriptionEntry {
                                    item: item.clone(),
                                    url: SDK_STREAM_URL.to_string(),
                                },
                            );
                        }
                        Ok(())
                    }
                    heartbeat::OperationOutcome::Completed(Err(e)) => {
                        Err(Error::ChannelClosed(format!("subscribe: {e}")))
                    }
                    heartbeat::OperationOutcome::TimedOut => {
                        Err(Error::Timeout(self.config.request_timeout()))
                    }
                    heartbeat::OperationOutcome::Cancelled => {
                        Err(Error::ChannelClosed("stream is shutting down".into()))
                    }
                }
            }
            None => Err(Error::ChannelClosed("stream is not active".into())),
        }
    }

    /// Remove the sole subscription and end this stream.
    ///
    /// The Runtime closes the shared stream when any topic is removed. If
    /// other topics remain, this returns [`Error::Unsupported`] without
    /// issuing the RPC. Use [`unsubscribe_all`](Self::unsubscribe_all) and
    /// open a new stream for the remaining topics, or use separate consumers.
    pub async fn unsubscribe(&self, subscription: Subscription) -> Result<()> {
        subscription.validate()?;
        self.end_subscriptions(Some(subscription)).await
    }

    /// Unregister all tracked topics in one RPC and end this stream.
    ///
    /// Call [`join`](Self::join) to wait for the driver and heartbeat to finish.
    /// Opening a replacement stream can interrupt delivery.
    pub async fn unsubscribe_all(&self) -> Result<()> {
        self.end_subscriptions(None).await
    }

    async fn end_subscriptions(&self, requested: Option<Subscription>) -> Result<()> {
        let mut guard = self.subscriptions.lock().await;
        guard.ensure_open()?;
        if let Some(item) = requested {
            if !guard.entries.values().any(|entry| entry.item == item) {
                return Err(Error::InvalidArgument(format!(
                    "subscription {item} is not on this stream"
                )));
            }
            if guard.entries.len() > 1 {
                return Err(Error::Unsupported(
                    "partial unsubscribe closes the entire gRPC stream; use unsubscribe_all() or separate consumers".into(),
                ));
            }
        }

        // Keep the snapshot and RPC under the control lock so a concurrent
        // subscribe cannot add a topic between the check and stream closure.
        let items: Vec<_> = guard
            .entries
            .values()
            .map(|entry| entry.item.clone())
            .collect();
        let event = codec::build_subscription_event(
            &self.config,
            self.options.consumer().group(),
            EventMeshProtocolType::EventMeshMessage,
            None,
            &items,
        )?;
        let resp = timed(
            self.config.request_timeout(),
            self.client.unsubscribe(event),
        )
        .await?;
        let response = codec::to_response(&resp);
        if !response.is_success() {
            return Err(Error::Server {
                code: response.code.unwrap_or(-1) as i32,
                message: response
                    .message
                    .unwrap_or_else(|| "unsubscribe failed".into()),
            });
        }
        guard.entries.clear();
        self.shutdown.cancel();
        Ok(())
    }

    /// Signal the stream driver and heartbeat task to stop.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Wait for stream shutdown and report task or transport failures.
    ///
    /// The driver stops dispatching when it observes a handler error or a
    /// Runtime rejection of a subscription or reply. It waits for handlers
    /// already running. Each reply has up to the configured request timeout
    /// to enter the outbound queue, including during shutdown. This does not
    /// bound application handler time or confirm delivery to the Runtime.
    ///
    /// Cancelling this wait preserves task ownership and pending results. Call
    /// `join()` again to finish waiting, or drop the consumer to abort its tasks.
    pub async fn join(&self) -> Result<()> {
        let mut driver = self.driver_handle.lock().await;
        driver.wait().await;
        self.shutdown.cancel();
        let mut heartbeat = self.heartbeat_handle.lock().await;
        heartbeat.wait().await;
        // No awaits after consuming either result: cancellation while waiting
        // for heartbeat cleanup must not discard a driver failure.
        let driver_result = driver
            .take_result()
            .unwrap_or(Ok(Ok(())))
            .map_err(|error| {
                Error::ChannelClosed(format!("gRPC consumer driver task panicked: {error}"))
            })?;
        let heartbeat_result = heartbeat.take_result().unwrap_or(Ok(())).map_err(|error| {
            Error::ChannelClosed(format!("gRPC consumer heartbeat task panicked: {error}"))
        });
        driver_result.and(heartbeat_result)
    }
}

impl Drop for GrpcStreamConsumer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

// ---------------------------------------------------------------------------
// GrpcWebhookConsumer
// ---------------------------------------------------------------------------

/// gRPC webhook consumer — a lightweight RPC-only client.
///
/// Registers webhook URLs with the runtime via unary gRPC RPCs.  The runtime
/// POSTs delivered messages to the registered URL over HTTP; the SDK does
/// not receive messages over gRPC for this consumer. Enable `http-server` for
/// the SDK's managed webhook server, or use your own HTTP endpoint to receive
/// the pushes.
///
/// A background heartbeat task keeps subscriptions alive. [`shutdown`](Self::shutdown)
/// and [`join`](Self::join) stop only local work; explicitly call
/// [`unsubscribe`](Self::unsubscribe) for registered topics and URLs first.
///
/// # Example
///
/// ```no_run
/// # use eventmesh::{
/// #     config::{ConsumerOptions, Endpoint, GrpcConfig},
/// #     GrpcChannel, GrpcWebhookConsumer, Subscription,
/// # };
/// # #[tokio::main]
/// # async fn main() -> eventmesh::Result<()> {
/// let channel = GrpcChannel::connect(
///     GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?),
/// ).await?;
/// let consumer = GrpcWebhookConsumer::new(
///     channel,
///     ConsumerOptions::new("consumer-group"),
/// ).await?;
/// consumer.subscribe(
///     [Subscription::new("t")],
///     "http://127.0.0.1:8080/cb",
/// ).await?;
/// consumer.join().await?;
/// # Ok(())
/// # }
/// ```
pub struct GrpcWebhookConsumer {
    client: ChannelClient,
    config: GrpcConfig,
    options: ConsumerOptions,
    subscriptions: Subscriptions,
    shutdown: CancellationToken,
    heartbeat_handle: Mutex<BackgroundTask<()>>,
}

impl GrpcWebhookConsumer {
    /// Create a webhook-registration consumer over `channel`.
    ///
    /// The Runtime delivers events to the registered URL over HTTP. Enable
    /// `http-server` for the SDK's managed webhook server, or use your own HTTP
    /// endpoint. A background heartbeat keeps registrations alive.
    pub async fn new(channel: GrpcChannel, options: ConsumerOptions) -> Result<Self> {
        options.validate()?;
        let (client, config) = channel.into_parts();
        let shutdown = CancellationToken::new();
        let subscriptions = Arc::new(Mutex::new(SubscriptionState::new(shutdown.clone())));

        let heartbeat_handle = heartbeat::spawn(
            client.clone(),
            config.clone(),
            options.clone(),
            Arc::clone(&subscriptions),
            // Webhook mode has no stream — stream_tx is always None.
            Arc::new(Mutex::new(None)),
            shutdown.clone(),
        );

        Ok(Self {
            client,
            config,
            options,
            subscriptions,
            shutdown,
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat_handle)),
        })
    }

    /// Register asynchronous subscriptions to an HTTP webhook URL.
    ///
    /// The Runtime cannot deliver webhook replies. Any synchronous subscription
    /// rejects the whole registration with [`Error::Unsupported`](crate::Error::Unsupported).
    /// The gRPC webhook sends only the data of a CloudEvent. To receive the
    /// original event and its attributes, use [`GrpcStreamConsumer`].
    pub async fn subscribe(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        let url = webhook_url.into();
        let items: Vec<_> = subscriptions.into_iter().collect();
        crate::webhook::validate_registration(&items, &url)?;
        subscribe_webhook_rpc(
            &self.client,
            &self.config,
            &self.options,
            &self.subscriptions,
            items,
            url,
        )
        .await
        .map(|_| ())
    }

    /// Remove subscriptions from the same webhook URL used by [`subscribe`](Self::subscribe).
    ///
    /// Call this before [`shutdown`](Self::shutdown) for each registered URL:
    /// stopping local heartbeat work does not unregister remote subscriptions.
    pub async fn unsubscribe(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        let url = webhook_url.into();
        crate::webhook::validate_webhook_url(&url)?;
        let items: Vec<_> = subscriptions.into_iter().collect();
        for item in &items {
            item.validate()?;
        }
        unsubscribe_webhook_rpc(
            &self.client,
            &self.config,
            &self.options,
            &self.subscriptions,
            items,
            url,
        )
        .await
        .map(|_| ())
    }

    /// Signal the heartbeat task to stop without unregistering remote subscriptions.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Wait for the heartbeat task to stop and report task failures.
    ///
    /// Cancelling this wait preserves task ownership and pending results. Call
    /// `join()` again to finish waiting, or drop the consumer to abort its tasks.
    pub async fn join(&self) -> Result<()> {
        let mut task = self.heartbeat_handle.lock().await;
        task.wait().await;
        self.shutdown.cancel();
        task.take_result().unwrap_or(Ok(())).map_err(|error| {
            Error::ChannelClosed(format!("gRPC webhook heartbeat task panicked: {error}"))
        })
    }
}

impl Drop for GrpcWebhookConsumer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

// ---------------------------------------------------------------------------
// Shared RPC helpers
// ---------------------------------------------------------------------------

/// Apply the config's default request timeout to a short unary RPC.
async fn timed<T>(timeout: Duration, f: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(timeout, f)
        .await
        .map_err(|_| Error::Timeout(timeout))?
}

async fn subscribe_webhook_rpc(
    client: &ChannelClient,
    config: &GrpcConfig,
    consumer: &ConsumerOptions,
    subscriptions: &Subscriptions,
    items: Vec<Subscription>,
    url: impl Into<String>,
) -> Result<PublishResponse> {
    let url = url.into();
    let event = codec::build_subscription_event(
        config,
        consumer.group(),
        EventMeshProtocolType::EventMeshMessage,
        Some(&url),
        &items,
    )?;
    let mut guard = subscriptions.lock().await;
    guard.ensure_open()?;
    let resp = timed(config.request_timeout(), client.subscribe_webhook(event)).await?;
    let response = codec::to_response(&resp);
    if response.is_success() {
        for item in items {
            guard.entries.insert(
                (item.topic.clone(), url.clone()),
                SubscriptionEntry {
                    item,
                    url: url.clone(),
                },
            );
        }
        Ok(response)
    } else {
        Err(Error::Server {
            code: response.code.unwrap_or(-1) as i32,
            message: response
                .message
                .unwrap_or_else(|| "subscribe failed".into()),
        })
    }
}

async fn unsubscribe_webhook_rpc(
    client: &ChannelClient,
    config: &GrpcConfig,
    consumer: &ConsumerOptions,
    subscriptions: &Subscriptions,
    items: Vec<Subscription>,
    url: impl Into<String>,
) -> Result<PublishResponse> {
    let url = url.into();
    if items.is_empty() {
        return Err(Error::InvalidArgument(
            "unsubscribe items must not be empty".into(),
        ));
    }

    // Webhook subscriptions: the server matches webhook clients by URL.
    // The URL must match the one used at subscribe time, otherwise the
    // WebhookTopicConfig entry is not removed and pushes continue.
    let url_ref = if url.is_empty() {
        None
    } else {
        Some(url.as_str())
    };
    let event = codec::build_subscription_event(
        config,
        consumer.group(),
        EventMeshProtocolType::EventMeshMessage,
        url_ref,
        &items,
    )?;
    let mut guard = subscriptions.lock().await;
    guard.ensure_open()?;
    let resp = timed(config.request_timeout(), client.unsubscribe(event)).await?;
    let response = codec::to_response(&resp);
    if response.is_success() {
        for item in &items {
            guard.entries.remove(&(item.topic.clone(), url.clone()));
        }
        Ok(response)
    } else {
        Err(Error::Server {
            code: response.code.unwrap_or(-1) as i32,
            message: response
                .message
                .unwrap_or_else(|| "unsubscribe failed".into()),
        })
    }
}

// ---------------------------------------------------------------------------
// Stream receive-loop driver (spawned, not public)
// ---------------------------------------------------------------------------

/// Stop reading when the set is full. A completed task still counts against
/// the limit until its result has been checked, so a serial handler failure
/// cannot release a slot for the next delivery.
fn spawn_stream_driver<L: MessageHandler>(
    mut stream: tonic::Streaming<PbCloudEvent>,
    reply_tx: mpsc::Sender<PbCloudEvent>,
    listener: Arc<L>,
    config: GrpcConfig,
    max_concurrent_handlers: usize,
    stream_tx: StreamTx,
    shutdown: CancellationToken,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let config = Arc::new(config);
        let mut handlers = JoinSet::new();
        let mut result = loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break Ok(()),
                Some(completed) = handlers.join_next(), if !handlers.is_empty() => {
                    if let Err(error) = handler_result(completed) {
                        break Err(error);
                    }
                }
                frame = stream.message(), if handlers.len() < max_concurrent_handlers => {
                    let event = match frame {
                        Ok(Some(event)) => event,
                        Ok(None) => break Ok(()),
                        Err(status) => break Err(Error::from(status)),
                    };
                    match codec::decode_stream_frame(&event) {
                        Ok(Some(message)) => {
                            handlers.spawn(handle_one(
                                event,
                                message,
                                Arc::clone(&listener),
                                reply_tx.clone(),
                                Arc::clone(&config),
                            ));
                        }
                        Ok(None) => debug!("received stream control frame"),
                        Err(error) => break Err(error),
                    }
                }
            }
        };

        // Stop the heartbeat and new subscriptions before draining outstanding
        // work. Dropping the consumer still aborts this task and its JoinSet.
        shutdown.cancel();
        *stream_tx.lock().await = None;
        while let Some(completed) = handlers.join_next().await {
            result = result.and(handler_result(completed));
        }
        result
    })
}

fn handler_result(completed: std::result::Result<Result<()>, JoinError>) -> Result<()> {
    completed.map_err(|error| {
        Error::ChannelClosed(format!("gRPC message handler task failed: {error}"))
    })?
}

/// A graceful shutdown lets in-flight handlers finish and enqueue their replies.
/// A stalled peer must not leave a handler waiting forever for queue capacity.
async fn handle_one<L: MessageHandler>(
    request: PbCloudEvent,
    message: Message,
    listener: Arc<L>,
    reply_tx: mpsc::Sender<PbCloudEvent>,
    config: Arc<GrpcConfig>,
) -> Result<()> {
    if let Some(reply) = listener.handle(message).await? {
        let event = build_reply(&reply, &request, &config)?;
        let timeout = config.request_timeout();
        tokio::time::timeout(timeout, reply_tx.send(event))
            .await
            .map_err(|_| Error::Timeout(timeout))?
            .map_err(|_| Error::ChannelClosed("gRPC reply channel closed".into()))?;
    }
    Ok(())
}

/// Build a reply CloudEvent (used by the stream receive loop when the listener
/// returns `Some(message)`).
///
/// The current request owns internal delivery and routing attributes. The
/// reply owns business attributes and content type; missing business
/// attributes can be inherited from the request. Client identity and
/// authentication always come from this consumer's configuration.
pub(crate) fn build_reply(
    reply: &Message,
    request: &PbCloudEvent,
    config: &GrpcConfig,
) -> Result<PbCloudEvent> {
    let mut event = encode_message(reply, config, DEFAULT_REPLY_PRODUCER_GROUP)?;
    for (key, value) in &request.attributes {
        if crate::common::metadata::is_transport_property(key) {
            continue;
        }
        if crate::common::metadata::is_delivery_property(key) {
            event.attributes.insert(key.clone(), value.clone());
        } else {
            event
                .attributes
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }
    codec::mark_as_reply(&mut event);
    Ok(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ProtocolKey;
    use crate::transport::grpc::codec::decode_message;

    fn config() -> GrpcConfig {
        GrpcConfig::new(crate::config::Endpoint::new("127.0.0.1", 10_205).unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn reply_waiting_for_queue_capacity_reports_timeout() {
        let config = Arc::new(config());
        let timeout = config.request_timeout();
        let message = Message::from(EventMeshMessage::new("orders", "request").unwrap());
        let request = encode_message(&message, &config, "producer").unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(request.clone()).await.unwrap();
        let listener = Arc::new(|message| async move { Ok(Some(message)) });
        let result = handle_one(request, message, listener, tx, config).await;
        assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn public_message_rejects_unknown_protocol() {
        let mut wire = codec::from_event_mesh_message(
            &EventMeshMessage::new("orders", "created").unwrap(),
            &config(),
            "producer",
        )
        .unwrap();
        wire.attributes.insert(
            ProtocolKey::PROTOCOL_TYPE.into(),
            crate::proto_gen::attr_str("openmessage"),
        );

        let error = decode_message(&wire).unwrap_err();
        assert!(matches!(
            error,
            Error::Protocol {
                transport: "grpc",
                ..
            }
        ));
    }

    #[test]
    fn native_reply_restores_routing_without_inheriting_sender_credentials() {
        let mut request = codec::from_event_mesh_message(
            &EventMeshMessage::new("orders", "request").unwrap(),
            &config(),
            "producer",
        )
        .unwrap();
        for (key, value) in [
            ("cluster", "request-cluster"),
            ("correlation99id", "request-id"),
            ("reply99to99client", "request-client"),
            ("req0sys", "request-system"),
            ("token", "sender-token"),
        ] {
            request
                .attributes
                .insert(key.into(), crate::proto_gen::attr_str(value));
        }
        let decoded = decode_message(&request).unwrap().into_event_mesh().unwrap();
        assert!(decoded.properties().is_empty());
        assert_eq!(
            decoded
                .delivery_context()
                .unwrap()
                .attribute("correlation99id"),
            Some("request-id")
        );

        let reply = build_reply(
            &Message::from(EventMeshMessage::new("orders", "reply").unwrap()),
            &request,
            &config(),
        )
        .unwrap();
        for key in ["cluster", "correlation99id", "reply99to99client", "req0sys"] {
            assert_eq!(reply.attributes.get(key), request.attributes.get(key));
        }
        assert!(!reply.attributes.contains_key("token"));
    }

    #[test]
    fn native_reply_preserves_ttl_outside_publish_range() {
        let request = codec::from_event_mesh_message(
            &EventMeshMessage::new("orders", "request").unwrap(),
            &config(),
            "producer",
        )
        .unwrap();
        let message = EventMeshMessage::builder()
            .topic("orders")
            .content("reply")
            .ttl_millis(i64::from(i32::MAX) + 1)
            .build()
            .unwrap();
        let reply = build_reply(&message.into(), &request, &config()).unwrap();
        let decoded = codec::to_event_mesh_message(&reply).unwrap();
        assert_eq!(decoded.ttl_millis(), Some(i64::from(i32::MAX) + 1));
        assert_eq!(decoded.content(), "reply");
    }

    fn consumer_with_tasks(
        driver: JoinHandle<Result<()>>,
        heartbeat: JoinHandle<()>,
    ) -> GrpcStreamConsumer {
        let config = config();
        GrpcStreamConsumer {
            client: ChannelClient::connect_lazy(&config).unwrap(),
            config,
            options: GrpcConsumerOptions::new("consumer"),
            subscriptions: Arc::new(Mutex::new(SubscriptionState::new(CancellationToken::new()))),
            shutdown: CancellationToken::new(),
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat)),
            stream_tx: Arc::new(Mutex::new(None)),
            driver_handle: Mutex::new(BackgroundTask::new(driver)),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_stream_join_preserves_driver_failure() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let consumer = consumer_with_tasks(
            tokio::spawn(async move {
                released.await.unwrap();
                Err(Error::Server {
                    code: 17,
                    message: "driver failure".into(),
                })
            }),
            tokio::spawn(async {}),
        );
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
        assert!(matches!(result, Err(Error::Server { code: 17, .. })));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_stream_join_during_cleanup_preserves_driver_panic() {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let consumer = consumer_with_tasks(
            tokio::spawn(async {
                panic!("driver regression");
            }),
            tokio::spawn(async move {
                released.await.unwrap();
            }),
        );
        for _ in 0..2 {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), consumer.join())
                    .await
                    .is_err()
            );
            assert!(consumer.shutdown.is_cancelled());
        }
        release.send(()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), consumer.join())
            .await
            .unwrap();
        assert!(matches!(result, Err(Error::ChannelClosed(message))
            if message.contains("driver regression")));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_webhook_join_preserves_heartbeat_panic() {
        let config = config();
        let consumer = GrpcWebhookConsumer::new(
            GrpcChannel::connect_lazy(config).unwrap(),
            ConsumerOptions::new("consumer"),
        )
        .await
        .unwrap();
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
    async fn webhook_shutdown_then_join_preserves_task_panic() {
        let config = config();
        let consumer = GrpcWebhookConsumer::new(
            GrpcChannel::connect_lazy(config).unwrap(),
            ConsumerOptions::new("consumer"),
        )
        .await
        .unwrap();
        *consumer.heartbeat_handle.lock().await = BackgroundTask::new(tokio::spawn(async {
            panic!("heartbeat panic");
        }));

        consumer.shutdown();
        let error = consumer.join().await.unwrap_err();
        assert!(matches!(error, Error::ChannelClosed(_)));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn public_message_preserves_cloud_event_protocol_and_reply_metadata() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("event-1")
            .source("urn:test")
            .ty("orders.created")
            .subject("orders")
            .data("application/json", serde_json::json!({"status": "created"}))
            .build()
            .expect("build event");
        let original = Message::CloudEvent(event);
        let mut request =
            encode_message(&original, &config(), "producer").expect("encode CloudEvent request");
        request.attributes.insert(
            "correlation-id".into(),
            crate::proto_gen::attr_str("request-7"),
        );

        let decoded = decode_message(&request).expect("decode CloudEvent request");
        assert!(matches!(decoded, Message::CloudEvent(_)));
        let reply = build_reply(&original, &request, &config()).expect("encode reply");
        assert_eq!(
            reply
                .attributes
                .get(ProtocolKey::PROTOCOL_TYPE)
                .map(crate::proto_gen::attr_as_str)
                .as_deref(),
            Some(EventMeshProtocolType::CloudEvents.as_str())
        );
        assert_eq!(
            reply
                .attributes
                .get("correlation-id")
                .map(crate::proto_gen::attr_as_str)
                .as_deref(),
            Some("request-7")
        );
    }
}
