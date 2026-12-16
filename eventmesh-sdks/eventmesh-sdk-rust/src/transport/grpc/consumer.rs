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
//!   dispatches delivered messages to a notification or request handler.
//!   The stream, receive loop, and heartbeat all run as background tasks.
//! - [`GrpcWebhookConsumer`] — a lightweight RPC-only client that registers
//!   webhook URLs with the runtime (the runtime POSTs delivered messages to
//!   the URL over HTTP).  No listener, no receive loop.
//!
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use tokio::sync::{mpsc, Mutex};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tracing::debug;

use crate::config::{ConsumerOptions, GrpcConfig, GrpcConsumerOptions};
use crate::error::{Error, Result};
use crate::grpc::GrpcChannel;
use crate::handler::{check_handler, Handlers};
use crate::message::Message;
#[cfg(test)]
use crate::model::EventMeshMessage;
#[cfg(all(test, feature = "cloud_events"))]
use crate::model::EventMeshProtocolType;
use crate::proto_gen::{PbCloudEvent, PbCloudEventAttributeValue};
use crate::subscription::Subscription;
use crate::transport::grpc::codec;
use crate::transport::grpc::heartbeat;
use crate::transport::grpc::subscription::Subscriptions;
use crate::transport::task::{combine_cleanup_results, BackgroundTask};
use crate::{DeliveryType, NotificationHandler, RequestHandler};

fn encode_message(
    message: Message,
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
/// Opening or extending a stream fails with [`Error::Unsupported`] if another
/// stream on the same [`GrpcChannel`] or one of its clones owns the group
/// and topic. Changing the delivery mode does not avoid this conflict.
///
/// With `cloud_events` enabled, deliveries preserve CloudEvents 0.3 and 1.0
/// versions. Unknown versions stop the stream with [`Error::Unsupported`].
/// For peers that label plain text as JSON, enable
/// `GrpcConsumerOptions::with_json_text_fallback(true)` with `cloud_events`.
/// Set mislabeled text to `text/plain` before replying. An invalid JSON text
/// reply fails the stream with [`Error::InvalidMessage`].
/// Use [`GrpcConsumerOptions::with_reply_producer_group`] to select a reply group.
///
/// # Example
///
/// ```no_run
/// # use eventmesh::{
/// #     config::{Endpoint, GrpcConfig, GrpcConsumerOptions},
/// #     GrpcChannel, GrpcStreamConsumer, Message, NotificationHandler, Subscription,
/// # };
/// # struct MyListener;
/// # impl NotificationHandler for MyListener {
/// #     async fn notify(&self, _: Message) -> eventmesh::Result<()> { Ok(()) }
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
#[must_use = "dropping the consumer stops the stream and heartbeat"]
pub struct GrpcStreamConsumer {
    subscriptions: Arc<Subscriptions>,
    only: Option<DeliveryType>,
    heartbeat_handle: Mutex<BackgroundTask<Result<()>>>,
    driver_handle: Mutex<BackgroundTask<Result<()>>>,
}

impl GrpcStreamConsumer {
    /// Open a notification stream for [`DeliveryType::Async`] subscriptions.
    /// The handler cannot send business replies.
    /// Use [`Self::open_requests`] for a request-only stream or
    /// [`Self::open_mixed`] when the application distinguishes both kinds.
    ///
    /// At least one initial subscription is required. Topics must be distinct.
    /// Use [`subscribe`](Self::subscribe) to add topics. Both current-thread and
    /// multi-thread Tokio runtimes are supported; keep the channel's runtime
    /// running to drive the stream and its background tasks. Establishment
    /// waits at most 15 seconds for the server's response headers, returning
    /// [`Error::Timeout`] if this deadline expires.
    ///
    /// Opening the stream does not await subscription acceptance. If the
    /// driver receives a rejection, [`join`](Self::join) reports
    /// [`Error::Server`](crate::Error::Server).
    pub async fn open<H: NotificationHandler>(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<Self> {
        Self::start(
            channel,
            options,
            subscriptions,
            Handlers::notifications(handler),
            |_| DeliveryType::Async,
        )
        .await
    }

    /// Open a stream for [`DeliveryType::Sync`] subscriptions where every
    /// delivery is a request.
    ///
    /// The callback returns one business reply. The SDK restores the current
    /// request's routing. The Java Runtime does not tag individual gRPC
    /// requests, so use [`Self::open_mixed`] if publishers also send notifications.
    /// Stream acceptance and shutdown follow [`Self::open`].
    pub async fn open_requests<H: RequestHandler>(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<Self> {
        Self::start(
            channel,
            options,
            subscriptions,
            Handlers::requests(handler),
            |_| DeliveryType::Sync,
        )
        .await
    }

    /// Open a stream carrying both notifications and requests.
    ///
    /// `classify` runs once per business delivery. Return [`DeliveryType::Async`]
    /// to call `notifications` or [`DeliveryType::Sync`] to call `requests`.
    /// Use an application-level distinction such as a dedicated topic or
    /// message type. The wire subscription type and broker correlation fields
    /// cannot establish whether an individual gRPC delivery expects a reply.
    /// Control frames bypass classification. Concurrency and shutdown follow
    /// [`Self::open`].
    ///
    /// For example, a Java and Rust application can agree to tag requests
    /// with the business property `operation=query` on a shared topic.
    ///
    /// ```no_run
    /// # use eventmesh::{config::GrpcConsumerOptions, GrpcChannel, GrpcStreamConsumer};
    /// # async fn run(channel: GrpcChannel) -> eventmesh::Result<()> {
    /// use eventmesh::{DeliveryType, EventMeshMessage, Message, Subscription};
    /// let consumer = GrpcStreamConsumer::open_mixed(
    ///     channel,
    ///     GrpcConsumerOptions::new("orders-consumer"),
    ///     [Subscription::new("orders")],
    ///     |message| match message.as_event_mesh().and_then(|m| m.get_prop("operation")) {
    ///         Some("query") => DeliveryType::Sync,
    ///         _ => DeliveryType::Async,
    ///     },
    ///     |notice: Message| async move {
    ///         println!("received {:?}", notice.kind());
    ///         Ok(())
    ///     },
    ///     |request: Message| async move {
    ///         let request = request.into_event_mesh()?;
    ///         Ok(EventMeshMessage::new(request.topic(), "accepted")?.into())
    ///     },
    /// ).await?;
    /// consumer.join().await
    /// # }
    /// ```
    pub async fn open_mixed(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        classify: impl Fn(&Message) -> DeliveryType + Send + Sync + 'static,
        notifications: impl NotificationHandler,
        requests: impl RequestHandler,
    ) -> Result<Self> {
        Self::start(
            channel,
            options,
            subscriptions,
            Handlers::both(notifications, requests),
            classify,
        )
        .await
    }

    async fn start<N: NotificationHandler, R: RequestHandler>(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handlers: Handlers<N, R>,
        classify: impl Fn(&Message) -> DeliveryType + Send + Sync + 'static,
    ) -> Result<Self> {
        options.validate()?;
        let only = handlers.only();
        let items = subscriptions.into_iter().collect::<Vec<_>>();
        for item in &items {
            check_handler(only, item.delivery_type)?;
        }
        let mut control = Subscriptions::new(channel, options.consumer().clone());
        let (reply_tx, stream) = control.open_stream(items).await?;
        let subscriptions = Arc::new(control);
        let heartbeat_handle = heartbeat::spawn(subscriptions.clone());
        let driver_handle = spawn_stream_driver(
            stream,
            reply_tx,
            Arc::new(StreamHandler { handlers, classify }),
            Arc::clone(&subscriptions),
            options,
        );

        Ok(Self {
            subscriptions,
            only,
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat_handle)),
            driver_handle: Mutex::new(BackgroundTask::new(driver_handle)),
        })
    }

    /// Add a subscription to the active stream.
    ///
    /// Success means the request was queued, not that the Runtime accepted it.
    /// As with [`open`](Self::open), [`join`](Self::join) reports Runtime
    /// rejections. A closed or backpressured stream returns an error here.
    /// Changing an active topic's mode or delivery type is unsupported.
    /// A dedicated stream rejects subscriptions of the other type locally.
    pub async fn subscribe(&self, subscription: Subscription) -> Result<()> {
        check_handler(self.only, subscription.delivery_type)?;
        self.subscriptions.subscribe(vec![subscription], None).await
    }

    /// Remove the sole subscription and end this stream.
    ///
    /// The Runtime closes the shared stream when any topic is removed. If
    /// other topics remain, this returns [`Error::Unsupported`] without
    /// issuing the RPC. Use [`unsubscribe_all`](Self::unsubscribe_all) and
    /// open a new stream for the remaining topics, or use separate consumers.
    /// On Runtime 1.12, this can also close other streams with the same
    /// consumer group, topic and delivery mode.
    pub async fn unsubscribe(&self, subscription: Subscription) -> Result<()> {
        subscription.validate()?;
        self.subscriptions.end_stream(Some(subscription)).await
    }

    /// Unregister all tracked topics in one RPC and end this stream.
    ///
    /// Call [`join`](Self::join) to wait for the driver and heartbeat to finish.
    /// Opening a replacement stream can interrupt delivery.
    /// Runtime 1.12 can close other streams in this group that share a topic
    /// and delivery mode, even when their client identities differ.
    pub async fn unsubscribe_all(&self) -> Result<()> {
        self.subscriptions.end_stream(None).await
    }

    /// Signal the stream driver and heartbeat task to stop.
    /// Wait for [`join`](Self::join) before opening a replacement stream.
    /// Any concurrent unsubscribe must also finish or be dropped. A timed-out
    /// or cancelled request may still reach Runtime after local shutdown.
    pub fn shutdown(&self) {
        self.subscriptions.shutdown.cancel();
    }

    /// Wait for stream shutdown and report task or transport failures.
    ///
    /// Terminal heartbeat errors, including a Runtime rejection, a permanent
    /// gRPC status such as permission denied or an invalid control response,
    /// also stop the driver and surface through this wait.
    /// A clean remote end of stream without local shutdown or a successful
    /// unsubscribe returns [`Error::ChannelClosed`]. Open a new stream to resume.
    /// If the heartbeat and driver both fail, [`Error::Cleanup`] retains the
    /// heartbeat error in `operation` and the driver error in `shutdown`.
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
        self.subscriptions.stop_stream();
        let mut heartbeat = self.heartbeat_handle.lock().await;
        heartbeat.wait().await;
        // No awaits after consuming either result: cancellation while waiting
        // for heartbeat cleanup must not discard a driver failure.
        combine_cleanup_results(
            task_result(&mut heartbeat, "consumer heartbeat"),
            task_result(&mut driver, "consumer driver"),
        )
    }
}

impl Drop for GrpcStreamConsumer {
    fn drop(&mut self) {
        self.subscriptions.stop_stream();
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
/// A background heartbeat task keeps subscriptions alive. Call [`close`](Self::close)
/// to unregister confirmed subscriptions and stop the task. [`shutdown`](Self::shutdown)
/// signals only local work. [`join`](Self::join) reports terminal heartbeat failures.
///
/// If a registration or removal fails, check
/// [`delivery_needs_verification`](Self::delivery_needs_verification). If Runtime
/// fails to restart the consumer group, every topic and URL can be affected.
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
/// // Run until the application is ready to stop.
/// consumer.close().await?;
/// # Ok(())
/// # }
/// ```
#[must_use = "dropping the consumer stops heartbeats without unregistering webhooks"]
pub struct GrpcWebhookConsumer {
    subscriptions: Arc<Subscriptions>,
    heartbeat_handle: Mutex<BackgroundTask<Result<()>>>,
}

impl GrpcWebhookConsumer {
    /// Create a webhook-registration consumer over `channel`.
    ///
    /// The Runtime delivers events to the registered URL over HTTP. Enable
    /// `http-server` for the SDK's managed webhook server, or use your own HTTP
    /// endpoint. A background heartbeat keeps registrations alive.
    pub async fn new(channel: GrpcChannel, options: ConsumerOptions) -> Result<Self> {
        options.validate()?;
        let subscriptions = Arc::new(Subscriptions::new(channel, options));
        let heartbeat_handle = heartbeat::spawn(subscriptions.clone());
        Ok(Self {
            subscriptions,
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat_handle)),
        })
    }

    /// Whether a webhook change on this handle may have interrupted delivery
    /// for the whole consumer group, including previously confirmed topics.
    ///
    /// Runtime can update the registry before restarting the group. Status 17
    /// or 18, a lost or invalid response, or cancellation of an in-flight
    /// change leaves the restart outcome uncertain. This includes registration
    /// replay and cleanup. Validation errors (6 and 7) and subscription ACL
    /// failures (20) precede registry changes and do not set this flag.
    /// The flag is also set when Runtime still requests registration (status 30)
    /// after accepting a webhook replay. Check for an old registration with
    /// the same URL and a different client identity.
    ///
    /// If true, verify actual delivery for each expected topic and callback.
    /// This flag stays set for the handle's lifetime because successful retries
    /// and heartbeats cannot prove recovery. A false value is not a health check.
    pub fn delivery_needs_verification(&self) -> bool {
        self.subscriptions.delivery_needs_verification()
    }

    /// Register asynchronous subscriptions to an HTTP webhook URL.
    ///
    /// Topics must be distinct within a batch. Changing an active topic's
    /// mode, delivery type or URL is unsupported. Use a separate consumer
    /// group for each independent webhook on the same topic.
    /// Use an absolute HTTP(S) URL with a reachable host and, if specified,
    /// a port in `1..=65535`. Invalid URLs fail before registration.
    /// The Runtime cannot deliver webhook replies. Any synchronous subscription
    /// rejects the whole registration with [`Error::Unsupported`](crate::Error::Unsupported).
    /// After a timeout, cancellation or uncertain failure, new topics remain
    /// reserved without heartbeats. You may retry with the same parameters
    /// unless Runtime returned status 17. That status can follow a failed
    /// broker restart. Check group ownership, [`unsubscribe`](Self::unsubscribe)
    /// the unconfirmed topics with their original parameters, then register
    /// again after the removal succeeds.
    /// A delayed registration may still take effect after a removal.
    ///
    /// The gRPC webhook sends only the data of a CloudEvent. To receive the
    /// original event and its attributes, use [`GrpcStreamConsumer`].
    pub async fn subscribe(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        self.subscriptions
            .subscribe(
                subscriptions.into_iter().collect(),
                Some(webhook_url.into()),
            )
            .await
    }

    /// Remove subscriptions from the same webhook URL used by [`subscribe`](Self::subscribe).
    ///
    /// Use the tracked topic, URL, mode and delivery type. Runtime 1.12 can
    /// also remove heartbeat records for other callbacks in the same group.
    /// An uncertain removal suspends heartbeats for the affected topics. Retry
    /// the removal or call [`close`](Self::close) for confirmed registrations.
    /// After shutdown, only unconfirmed registrations can be removed explicitly.
    pub async fn unsubscribe(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        self.subscriptions
            .unsubscribe_webhook(subscriptions.into_iter().collect(), webhook_url.into())
            .await
    }

    /// Drain any submitted heartbeat, stop scheduling, unregister confirmed
    /// subscriptions by URL, then wait for the heartbeat task to finish.
    ///
    /// Failed unregisters remain tracked for a later `close()`. No new
    /// subscriptions are accepted after closing starts. This can be called
    /// after [`shutdown`](Self::shutdown) or a failed [`join`](Self::join).
    /// Once confirmed removals succeed, [`Error::UnconfirmedSubscriptions`]
    /// reports registrations whose original request may have taken effect.
    /// They are not removed automatically. Use [`unsubscribe`](Self::unsubscribe)
    /// with the original parameters to attempt explicit cleanup.
    pub async fn close(&self) -> Result<()> {
        let unregister = self.subscriptions.close_webhooks().await;
        combine_cleanup_results(unregister, self.join().await)
    }

    /// Signal the heartbeat task to stop without unregistering remote subscriptions.
    pub fn shutdown(&self) {
        self.subscriptions.shutdown.cancel();
    }

    /// Wait for the heartbeat task to stop and report task failures.
    ///
    /// A Runtime refusal, permanent gRPC status (such as permission denied)
    /// or invalid response during heartbeat or replay ends the task.
    /// Status 30 triggers a replay. If Runtime accepts that replay but the
    /// very next heartbeat gets status 30 again, this returns [`Error::Server`]
    /// with code 30. Verify group ownership before cleaning up with [`Self::close`].
    /// Transient transport failures and timeouts retry on the next tick.
    ///
    /// Cancelling this wait preserves task ownership and pending results. Call
    /// `join()` again to finish waiting, or drop the consumer to abort its tasks.
    pub async fn join(&self) -> Result<()> {
        let mut task = self.heartbeat_handle.lock().await;
        task.wait().await;
        self.subscriptions.shutdown.cancel();
        task_result(&mut task, "webhook heartbeat")
    }
}

impl Drop for GrpcWebhookConsumer {
    fn drop(&mut self) {
        self.subscriptions.shutdown.cancel();
    }
}

fn task_result(task: &mut BackgroundTask<Result<()>>, name: &str) -> Result<()> {
    task.take_result()
        .unwrap_or(Ok(Ok(())))
        .map_err(|error| Error::ChannelClosed(format!("gRPC {name} task panicked: {error}")))?
}

// ---------------------------------------------------------------------------
// Stream receive-loop driver (spawned, not public)
// ---------------------------------------------------------------------------

/// Stop reading when the set is full. A completed task still counts against
/// the limit until its result has been checked, so a serial handler failure
/// cannot release a slot for the next delivery.
fn spawn_stream_driver<
    N: NotificationHandler,
    R: RequestHandler,
    C: Fn(&Message) -> DeliveryType + Send + Sync + 'static,
>(
    mut stream: tonic::Streaming<PbCloudEvent>,
    reply_tx: mpsc::Sender<PbCloudEvent>,
    listener: Arc<StreamHandler<N, R, C>>,
    subscriptions: Arc<Subscriptions>,
    options: GrpcConsumerOptions,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let shutdown = &subscriptions.shutdown;
        let config = Arc::new(subscriptions.config.clone());
        let options = Arc::new(options);
        let mut handlers = JoinSet::new();
        let mut remote_eof = false;
        let mut result = loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break Ok(()),
                Some(completed) = handlers.join_next(), if !handlers.is_empty() => {
                    if let Err(error) = handler_result(completed) {
                        break Err(error);
                    }
                }
                frame = stream.message(), if handlers.len() < options.max_concurrent_handlers() => {
                    let event = match frame {
                        Ok(Some(event)) => event,
                        Ok(None) => {
                            remote_eof = !shutdown.is_cancelled();
                            break Ok(());
                        }
                        Err(status) => break Err(Error::from(status)),
                    };
                    // Decoding consumes the frame. Only request-capable streams
                    // need to preserve wire attributes for a possible reply.
                    let metadata = if listener.handlers.only() == Some(DeliveryType::Async) {
                        ReplyMetadata::default()
                    } else {
                        ReplyMetadata::from(&event)
                    };
                    match codec::decode_stream_frame(event, options.json_text_fallback()) {
                        Ok(Some(message)) => {
                            handlers.spawn(handle_one(
                                metadata,
                                message,
                                Arc::clone(&listener),
                                reply_tx.clone(),
                                Arc::clone(&config),
                                Arc::clone(&options),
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
        while let Some(completed) = handlers.join_next().await {
            result = result.and(handler_result(completed));
        }
        // Preserve a specific handler failure over a generic disconnect.
        if remote_eof && result.is_ok() {
            result = subscriptions.check_stream_eof().await;
        }
        subscriptions.stop_stream();
        result
    })
}

fn handler_result(completed: std::result::Result<Result<()>, JoinError>) -> Result<()> {
    completed.map_err(|error| {
        Error::ChannelClosed(format!("gRPC message handler task failed: {error}"))
    })?
}

struct StreamHandler<N, R, C> {
    handlers: Handlers<N, R>,
    classify: C,
}

/// A graceful shutdown lets in-flight handlers finish and enqueue their replies.
/// A stalled peer must not leave a handler waiting forever for queue capacity.
async fn handle_one<
    N: NotificationHandler,
    R: RequestHandler,
    C: Fn(&Message) -> DeliveryType + Send + Sync,
>(
    metadata: ReplyMetadata,
    message: Message,
    listener: Arc<StreamHandler<N, R, C>>,
    reply_tx: mpsc::Sender<PbCloudEvent>,
    config: Arc<GrpcConfig>,
    options: Arc<GrpcConsumerOptions>,
) -> Result<()> {
    match (listener.classify)(&message) {
        DeliveryType::Async => {
            drop(metadata);
            listener.handlers.notifications.notify(message).await
        }
        DeliveryType::Sync => {
            let reply = listener.handlers.requests.handle_request(message).await?;
            let event = build_reply(reply, metadata, &config, options.reply_producer_group())?;
            let timeout = config.request_timeout();
            tokio::time::timeout(timeout, reply_tx.send(event))
                .await
                .map_err(|_| Error::Timeout(timeout))?
                .map_err(|_| Error::ChannelClosed("gRPC reply channel closed".into()))
        }
    }
}

/// Preserve routing and inheritable attributes in their original protobuf
/// types. The handler owns the payload and never needs a second copy of it.
#[derive(Default)]
pub(crate) struct ReplyMetadata {
    route: Vec<(String, PbCloudEventAttributeValue)>,
    properties: Vec<(String, PbCloudEventAttributeValue)>,
}

impl From<&PbCloudEvent> for ReplyMetadata {
    fn from(request: &PbCloudEvent) -> Self {
        use crate::common::metadata::{classify, WireAttribute};
        use crate::common::ProtocolKey;

        let mut metadata = Self::default();
        let request_schema = codec::schema_key(&request.spec_version);
        for (key, value) in &request.attributes {
            let target = match classify(key) {
                WireAttribute::Transport | WireAttribute::Storage => continue,
                WireAttribute::ReplyRoute => &mut metadata.route,
                WireAttribute::Other => {
                    // A reply has its own sequence, status and schema.
                    if key == request_schema
                        || crate::transport::metadata::SEQNUM_FIRST.contains(&key.as_str())
                        || matches!(
                            key.as_str(),
                            ProtocolKey::GRPC_RESPONSE_CODE
                                | ProtocolKey::GRPC_RESPONSE_MESSAGE
                                | ProtocolKey::GRPC_RESPONSE_TIME
                        )
                    {
                        continue;
                    }
                    &mut metadata.properties
                }
            };
            target.push((key.clone(), value.clone()));
        }
        metadata
    }
}

/// Build the wire event from a request handler's reply.
///
/// The current request owns internal delivery and routing attributes. The
/// reply owns business attributes and content type; missing business
/// attributes can be inherited from the request. Client identity and
/// authentication always come from this consumer's configuration.
pub(crate) fn build_reply(
    reply: Message,
    metadata: ReplyMetadata,
    config: &GrpcConfig,
    producer_group: &str,
) -> Result<PbCloudEvent> {
    #[cfg(feature = "cloud_events")]
    let metadata = {
        let mut metadata = metadata;
        if let Message::CloudEvent(event) = &reply {
            // A fresh reply can inherit the topic, but a native request's
            // business properties must never replace CloudEvent fields.
            metadata.properties.retain(|(key, _)| {
                key == crate::common::ProtocolKey::SUBJECT
                    || !crate::transport::validation::is_cloud_event_field(event, key)
            });
        }
        metadata
    };
    let mut event = encode_message(reply, config, producer_group)?;
    event.attributes.extend(metadata.route);
    for (key, value) in metadata.properties {
        if let std::collections::hash_map::Entry::Vacant(entry) = event.attributes.entry(key) {
            crate::transport::validate_extension_name(entry.key())?;
            entry.insert(value);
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

    #[cfg(feature = "cloud_events")]
    #[test]
    fn fallback_text_requires_relabeling_before_reply() {
        use cloudevents::{AttributesWriter, EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("legacy")
            .source("urn:orders")
            .ty("orders.request")
            .subject("orders")
            .data("text/plain", "pong")
            .build()
            .unwrap();
        let mut request = codec::from_cloudevent(event, &config(), "requester").unwrap();
        request.attributes.insert(
            ProtocolKey::DATA_CONTENT_TYPE.into(),
            crate::proto_gen::attr_str("application/order+json"),
        );
        let mut reply = codec::decode_stream_frame(request.clone(), true)
            .unwrap()
            .unwrap();
        assert!(matches!(
            build_reply(reply.clone(), (&request).into(), &config(), "replies"),
            Err(Error::InvalidMessage(_))
        ));
        let Message::CloudEvent(event) = &mut reply else {
            panic!("expected a CloudEvent");
        };
        event.set_datacontenttype(Some("text/plain"));
        let kind = reply.kind();
        let wire = build_reply(reply, (&request).into(), &config(), "replies").unwrap();
        assert_eq!(
            codec::decode_request_reply(wire.clone()).unwrap().kind(),
            kind
        );
        assert_eq!(codec::get_text_data(wire.data).unwrap(), "pong");
    }

    #[tokio::test(start_paused = true)]
    async fn reply_waiting_for_queue_capacity_reports_timeout() {
        let config = Arc::new(config());
        let timeout = config.request_timeout();
        let message = Message::from(EventMeshMessage::new("orders", "request").unwrap());
        let request = encode_message(message.clone(), &config, "producer").unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(request.clone()).await.unwrap();
        let listener = Arc::new(StreamHandler {
            handlers: Handlers::requests(|message: Message| async move { Ok(message) }),
            classify: |_: &Message| DeliveryType::Sync,
        });
        let result = handle_one(
            ReplyMetadata::from(&request),
            message,
            listener,
            tx,
            config,
            Arc::new(GrpcConsumerOptions::new("consumer")),
        )
        .await;
        assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn public_message_rejects_unknown_protocol() {
        let mut wire = codec::from_event_mesh_message(
            EventMeshMessage::new("orders", "created").unwrap(),
            &config(),
            "producer",
        )
        .unwrap();
        wire.attributes.insert(
            ProtocolKey::PROTOCOL_TYPE.into(),
            crate::proto_gen::attr_str("openmessage"),
        );

        let error = decode_message(wire, false).unwrap_err();
        assert!(matches!(
            error,
            Error::Protocol {
                transport: "grpc",
                ..
            }
        ));
    }

    #[test]
    fn native_reply_sequence_belongs_to_the_reply_even_with_an_http_request_alias() {
        let mut request = codec::from_event_mesh_message(
            EventMeshMessage::new("orders", "request").unwrap(),
            &config(),
            "producer",
        )
        .unwrap();
        request
            .attributes
            .insert("bizseqno".into(), crate::proto_gen::attr_str("old"));
        let reply = EventMeshMessage::builder()
            .topic("orders")
            .content("answer")
            .biz_seq_no("reply")
            .unique_id("unique-reply")
            .build()
            .unwrap();
        let mut wire =
            build_reply(reply.into(), (&request).into(), &config(), "responder").unwrap();
        assert!(!wire.attributes.contains_key("bizseqno"));
        // Older or foreign responders may still echo the request alias.
        wire.attributes
            .insert("bizseqno".into(), crate::proto_gen::attr_str("old"));
        for (seq, expected) in [("reply", "reply"), (" ", "old")] {
            wire.attributes
                .insert("seqnum".into(), crate::proto_gen::attr_str(seq));
            let decoded = codec::decode_request_reply(wire.clone())
                .unwrap()
                .into_event_mesh()
                .unwrap();
            assert_eq!(decoded.biz_seq_no(), Some(expected));
            assert_eq!(decoded.unique_id(), Some("unique-reply"));
            assert_eq!(decoded.get_prop("seqnum"), None);
            assert_eq!(decoded.get_prop("bizseqno"), None);
        }
    }

    #[test]
    fn native_reply_restores_routing_without_inheriting_sender_credentials() {
        let mut request = codec::from_event_mesh_message(
            EventMeshMessage::new("orders", "request").unwrap(),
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
            ("passwd", "sender-password"),
        ] {
            request
                .attributes
                .insert(key.into(), crate::proto_gen::attr_str(value));
        }
        let decoded = decode_message(request.clone(), false)
            .unwrap()
            .into_event_mesh()
            .unwrap();
        assert!(decoded.properties().is_empty());
        for key in ["token", "passwd"] {
            assert!(decoded.delivery_context().unwrap().attribute(key).is_none());
        }
        assert_eq!(
            decoded
                .delivery_context()
                .unwrap()
                .attribute("correlation99id"),
            Some("request-id")
        );

        let reply = build_reply(
            Message::from(EventMeshMessage::new("orders", "reply").unwrap()),
            (&request).into(),
            &config(),
            "reply-group",
        )
        .unwrap();
        assert_eq!(
            reply.attributes[ProtocolKey::PRODUCERGROUP],
            crate::proto_gen::attr_str("reply-group")
        );
        for key in ["cluster", "correlation99id", "reply99to99client", "req0sys"] {
            assert_eq!(reply.attributes.get(key), request.attributes.get(key));
        }
        assert!(!reply.attributes.contains_key("token"));
        assert_eq!(
            reply.attributes[ProtocolKey::PASSWD],
            crate::proto_gen::attr_str(config().credentials().password())
        );
    }

    #[test]
    fn native_reply_preserves_ttl_outside_publish_range() {
        let request = codec::from_event_mesh_message(
            EventMeshMessage::new("orders", "request").unwrap(),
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
        let reply =
            build_reply(message.into(), (&request).into(), &config(), "reply-group").unwrap();
        let decoded = codec::to_event_mesh_message(reply).unwrap();
        assert_eq!(decoded.ttl_millis(), Some(i64::from(i32::MAX) + 1));
        assert_eq!(decoded.content(), "reply");
    }

    fn consumer_with_tasks(
        driver: JoinHandle<Result<()>>,
        heartbeat: JoinHandle<Result<()>>,
    ) -> GrpcStreamConsumer {
        GrpcStreamConsumer {
            only: Some(DeliveryType::Async),
            subscriptions: Arc::new(Subscriptions::new(
                GrpcChannel::connect_lazy(config()).unwrap(),
                ConsumerOptions::new("consumer"),
            )),
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat)),
            driver_handle: Mutex::new(BackgroundTask::new(driver)),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stream_join_preserves_terminal_heartbeat_and_handler_failures() {
        let consumer = consumer_with_tasks(
            tokio::spawn(async { Err(Error::Timeout(Duration::from_secs(1))) }),
            tokio::spawn(async {
                Err(Error::Server {
                    code: 20,
                    message: "rejected".into(),
                })
            }),
        );
        assert!(matches!(
            consumer.join().await,
            Err(Error::Cleanup { operation, shutdown })
                if matches!(*operation, Error::Server { code: 20, .. })
                && matches!(*shutdown, Error::Timeout(_))
        ));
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
            tokio::spawn(async { Ok(()) }),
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
                Ok(())
            }),
        );
        for _ in 0..2 {
            assert!(
                tokio::time::timeout(Duration::from_secs(1), consumer.join())
                    .await
                    .is_err()
            );
            assert!(consumer.subscriptions.shutdown.is_cancelled());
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
    fn cloud_event_reply_owns_its_status_time_and_schema() {
        use cloudevents::{AttributesReader, Data, EventBuilder, EventBuilderV10};

        let request = EventBuilderV10::new()
            .id("request")
            .source("urn:orders")
            .ty("order.requested")
            .subject("orders")
            .time("2025-01-01T00:00:00Z")
            .data_with_schema("text/plain", "https://example.org/request", "ping")
            .extension("statuscode", "processing")
            .extension("responsemessage", "received")
            .extension("tenant", "store")
            .build()
            .unwrap();
        let wire = codec::from_cloudevent(request.clone(), &config(), "producer").unwrap();
        let Some(Message::CloudEvent(delivered)) =
            codec::decode_stream_frame(wire.clone(), false).unwrap()
        else {
            panic!("expected a CloudEvent delivery")
        };
        assert_eq!(
            delivered.extension("statuscode"),
            request.extension("statuscode")
        );
        assert_eq!(
            delivered.extension("responsemessage"),
            request.extension("responsemessage")
        );
        let mut reply = EventBuilderV10::new()
            .id("reply")
            .source("urn:orders")
            .ty("order.accepted")
            .subject("orders")
            .data("application/json", r#"{"accepted":true}"#)
            .build()
            .unwrap();
        let fresh = build_reply(
            reply.clone().into(),
            (&wire).into(),
            &config(),
            "reply-group",
        )
        .unwrap();
        assert!(fresh.attributes.contains_key("tenant"));
        assert_eq!(
            fresh.attributes[ProtocolKey::PRODUCERGROUP],
            crate::proto_gen::attr_str("reply-group")
        );
        for key in ["time", "dataschema", "statuscode", "responsemessage"] {
            assert!(!fresh.attributes.contains_key(key), "inherited {key}");
        }
        reply.set_extension("statuscode", "approved");
        reply.set_extension("responsemessage", "done");
        let marked = build_reply(
            reply.clone().into(),
            (&wire).into(),
            &config(),
            "reply-group",
        )
        .unwrap();
        let Message::CloudEvent(decoded) = codec::decode_request_reply(marked).unwrap() else {
            panic!("expected a CloudEvent reply")
        };
        assert_eq!(
            decoded.extension("statuscode"),
            reply.extension("statuscode")
        );
        assert_eq!(
            decoded.extension("responsemessage"),
            reply.extension("responsemessage")
        );
        assert_eq!(decoded.time(), None);
        assert_eq!(
            decoded.data(),
            Some(&Data::Json(serde_json::json!({"accepted": true})))
        );
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn a_reply_inherits_schemaurl_only_when_it_is_a_business_extension() {
        use cloudevents::{EventBuilder, EventBuilderV03, EventBuilderV10};

        let request = EventBuilderV03::new()
            .id("request")
            .source("urn:orders")
            .ty("order.requested")
            .subject("orders")
            .data_with_schema("text/plain", "https://example.org/request", "ping")
            .build()
            .unwrap();
        let wire = codec::from_cloudevent(request, &config(), "producer").unwrap();
        let reply = EventBuilderV10::new()
            .id("reply")
            .source("urn:orders")
            .ty("order.accepted")
            .data("text/plain", "pong")
            .build()
            .unwrap();
        let result = build_reply(
            reply.clone().into(),
            (&wire).into(),
            &config(),
            "reply-group",
        )
        .unwrap();
        assert_eq!(codec::get_subject(&result), "orders");
        assert!(!result.attributes.contains_key("schemaurl"));

        let mut request = reply.clone();
        request.set_extension("schemaurl", "business");
        let wire = codec::from_cloudevent(request, &config(), "producer").unwrap();
        let result = build_reply(reply.into(), (&wire).into(), &config(), "reply-group").unwrap();
        assert_eq!(
            crate::proto_gen::attr_as_str(&result.attributes["schemaurl"]),
            "business"
        );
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
            encode_message(original, &config(), "producer").expect("encode CloudEvent request");
        request.attributes.insert(
            "correlation99id".into(),
            crate::proto_gen::attr_str("request-7"),
        );
        request
            .attributes
            .insert("token".into(), crate::proto_gen::attr_str("sender-token"));
        request.attributes.insert(
            "passwd".into(),
            crate::proto_gen::attr_str("sender-password"),
        );
        let decoded = decode_message(request.clone(), false).expect("decode CloudEvent request");
        let Message::CloudEvent(delivery) = &decoded else {
            panic!("expected a CloudEvent");
        };
        for key in ["token", "passwd"] {
            assert!(delivery.extension(key).is_none());
        }
        let reply = build_reply(decoded, (&request).into(), &config(), "reply-group")
            .expect("encode reply");
        assert!(!reply.attributes.contains_key("token"));
        assert_eq!(
            reply.attributes[ProtocolKey::PASSWD],
            crate::proto_gen::attr_str(config().credentials().password())
        );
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
                .get("correlation99id")
                .map(crate::proto_gen::attr_as_str)
                .as_deref(),
            Some("request-7")
        );
    }
}
