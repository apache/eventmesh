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
//!   dispatches deliveries to a notification, request or mixed handler.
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
use tracing::{debug, warn};

use super::GrpcChannel;
use crate::config::{validate_group, GrpcConfig, GrpcConsumerOptions};
use crate::error::{Error, Result};
use crate::message::Message;
use crate::proto_gen::{PbCloudEvent, PbCloudEventAttributeValue};
use crate::subscription::Subscription;
use crate::transport::grpc::codec;
use crate::transport::grpc::heartbeat::Subscriptions;
use crate::transport::grpc::subscription::{StreamSubscriptions, WebhookSubscriptions};
use crate::transport::task::BackgroundTask;
use crate::{combine_cleanup_results, NotificationHandler, RequestHandler};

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
    subscriptions: Arc<StreamSubscriptions>,
    heartbeat_handle: Mutex<BackgroundTask<Result<()>>>,
    driver_handle: Mutex<BackgroundTask<Result<()>>>,
}

impl GrpcStreamConsumer {
    /// Treat every business delivery as a notification, regardless of the
    /// subscription's delivery type. The handler cannot send business replies.
    /// The reply producer group is unused and can be left blank.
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
        Self::start(channel, options, subscriptions, Notifications(handler)).await
    }

    /// Treat every business delivery as a request, regardless of the
    /// subscription's delivery type.
    ///
    /// The SDK restores the request's routing and fills a missing CloudEvent
    /// subject. Business properties come from the callback's reply. Missing
    /// business IDs and TTL follow the normal gRPC send defaults.
    /// The Java Runtime does not tag individual gRPC
    /// requests, so use [`Self::open_mixed`] if publishers also send notifications.
    /// Stream acceptance and shutdown follow [`Self::open`].
    pub async fn open_requests<H: RequestHandler>(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<Self> {
        Self::start(channel, options, subscriptions, Requests(handler)).await
    }

    /// Open a stream carrying both notifications and requests.
    ///
    /// Handle each business delivery once. Return `Ok(Some(reply))` to
    /// send a reply using the current request's routing, or `Ok(None)` to
    /// finish a notification. Reply properties follow [`Self::open_requests`].
    /// An error stops the stream and reaches
    /// [`Self::join`]. Control frames bypass the handler.
    ///
    /// Use a topic or business field agreed with the publisher. The subscription
    /// type and broker correlation fields cannot reliably identify a request.
    /// Returning `None` for a request can leave its caller waiting until timeout.
    /// Concurrency and shutdown follow [`Self::open`].
    ///
    /// ```no_run
    /// # use eventmesh::{config::GrpcConsumerOptions, GrpcChannel, GrpcStreamConsumer};
    /// # async fn run(channel: GrpcChannel) -> eventmesh::Result<()> {
    /// use eventmesh::{EventMeshMessage, Message, Subscription};
    /// let consumer = GrpcStreamConsumer::open_mixed(
    ///     channel,
    ///     GrpcConsumerOptions::new("orders-consumer"),
    ///     [Subscription::new("orders")],
    ///     |message: Message| async move {
    ///         let order = message.into_event_mesh()?;
    ///         if order.get_prop("operation") == Some("query") {
    ///             let reply = EventMeshMessage::new(order.topic(), "accepted")?;
    ///             Ok(Some(reply.into()))
    ///         } else {
    ///             println!("received {}", order.content());
    ///             Ok(None)
    ///         }
    ///     },
    /// ).await?;
    /// consumer.join().await
    /// # }
    /// ```
    pub async fn open_mixed<Fut>(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: impl Fn(Message) -> Fut + Send + Sync + 'static,
    ) -> Result<Self>
    where
        Fut: Future<Output = Result<Option<Message>>> + Send,
    {
        Self::start(channel, options, subscriptions, handler).await
    }

    async fn start<H: StreamHandler>(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<Self> {
        options.validate(H::MAY_REPLY)?;
        let items = subscriptions.into_iter().collect::<Vec<_>>();
        let mut control = StreamSubscriptions::new(channel, options.group());
        let (reply_tx, stream) = control.open_stream(items).await?;
        let subscriptions = Arc::new(control);
        let heartbeat_handle = Subscriptions::Stream(subscriptions.clone()).spawn()?;
        let driver_handle = spawn_stream_driver(
            stream,
            reply_tx,
            Arc::new(handler),
            Arc::clone(&subscriptions),
            options,
        );

        Ok(Self {
            subscriptions,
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
    /// New topics use the same handler as the original stream.
    pub async fn subscribe(&self, subscription: Subscription) -> Result<()> {
        self.subscriptions.subscribe(subscription).await
    }

    /// Unregister all tracked topics in one RPC and end this stream.
    ///
    /// Removing any topic closes the shared stream on the Runtime. Use
    /// separate consumers for topics with independent lifecycles.
    /// Call [`join`](Self::join) to wait for the driver and heartbeat to finish.
    /// Opening a replacement stream can interrupt delivery.
    /// Runtime 1.12 can close other streams in this group that share a topic
    /// and delivery mode, even when their client identities differ.
    pub async fn unsubscribe_all(&self) -> Result<()> {
        self.subscriptions.end_stream().await
    }

    /// Signal the stream driver and heartbeat task to stop.
    /// The driver stops dispatching new deliveries and lets running handlers
    /// finish. Runtime can commit a delivery before the handler runs, so
    /// messages in flight at shutdown may never reach the application.
    /// Wait for [`join`](Self::join) before opening a replacement stream.
    /// Any concurrent unsubscribe must also finish or be dropped. A timed-out
    /// or cancelled request may still reach Runtime after local shutdown.
    pub fn shutdown(&self) {
        self.subscriptions.control.shutdown.cancel();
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
    /// to enter the outbound queue, including during shutdown. If any reply
    /// was queued and the response stream is still open, the driver allows
    /// one more request timeout for the Runtime to finish the stream. This
    /// also applies after a handler or decoding failure. During this wait
    /// no new deliveries are dispatched. If the driver reads any business
    /// frames during this wait, it logs one warning with the group and
    /// `skipped_deliveries` count. Unread frames are outside that count.
    /// Skipping deliveries does not fail `join()`. An earlier failure takes
    /// precedence over a late rejection or timeout. This does not bound
    /// handler time or confirm broker delivery.
    ///
    /// Only the first completed `join()` receives the terminal result. Other
    /// concurrent or later calls return `Ok(())` even if the stream failed.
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
/// After a failed or cancelled registration or removal, verify delivery for
/// every topic and URL in the group. Runtime may have updated its registry
/// before failing to restart the consumer group.
///
/// # Example
///
/// ```no_run
/// # use eventmesh::{
/// #     config::{Endpoint, GrpcConfig},
/// #     GrpcChannel, GrpcWebhookConsumer, Subscription,
/// # };
/// # #[tokio::main]
/// # async fn main() -> eventmesh::Result<()> {
/// let channel = GrpcChannel::connect(
///     GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?),
/// ).await?;
/// let consumer = GrpcWebhookConsumer::new(channel, "consumer-group")?;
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
    subscriptions: Arc<WebhookSubscriptions>,
    heartbeat_handle: Mutex<BackgroundTask<Result<()>>>,
}

impl GrpcWebhookConsumer {
    /// Create a webhook consumer for a nonblank group over `channel`.
    ///
    /// The Runtime delivers events to the registered URL over HTTP. Enable
    /// `http-server` for the SDK's managed webhook server, or use your own HTTP
    /// endpoint. A background heartbeat keeps registrations alive.
    /// Returns [`Error::Config`] outside an active Tokio runtime.
    pub fn new(channel: GrpcChannel, group: impl Into<String>) -> Result<Self> {
        let group = group.into();
        validate_group("consumer", &group)?;
        let subscriptions = Arc::new(WebhookSubscriptions::new(channel, group));
        let heartbeat_handle = Subscriptions::Webhook(subscriptions.clone()).spawn()?;
        Ok(Self {
            subscriptions,
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat_handle)),
        })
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
    /// For native Protobuf, Runtime 1.12.0 converts the serialized `Any` to
    /// text before posting. Invalid UTF-8 bytes are lost before the callback
    /// can check them. Keep legacy Protobuf traffic on its original reader.
    pub async fn subscribe(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        self.subscriptions
            .subscribe(subscriptions.into_iter().collect(), webhook_url.into())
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
            .unsubscribe(subscriptions.into_iter().collect(), webhook_url.into())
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
    ///
    /// This calls [`Self::join`] and reports any heartbeat failure still pending.
    /// Cancelling the wait leaves the task result available. After a completed
    /// join, `close()` reports only the outcome of this cleanup attempt.
    pub async fn close(&self) -> Result<()> {
        let unregister = self.subscriptions.close().await;
        combine_cleanup_results(unregister, self.join().await)
    }

    /// Signal the heartbeat task to stop without unregistering remote subscriptions.
    pub fn shutdown(&self) {
        self.subscriptions.control.shutdown.cancel();
    }

    /// Wait for the heartbeat task to stop and report task failures.
    ///
    /// A Runtime refusal, permanent gRPC status (such as permission denied)
    /// or invalid response during heartbeat or replay ends the task.
    /// Each heartbeat with status 30 logs a warning and replays active
    /// subscriptions one URL at a time. After a transient failure or timeout,
    /// the SDK continues with the remaining URLs and keeps the heartbeat
    /// running. Another replay requires another status 30. If warnings
    /// persist, check for an old client identity on the same callback URL.
    ///
    /// Only the first completed `join()`, including the one inside [`Self::close`],
    /// receives the task result. Other concurrent or later `join()` calls return
    /// `Ok(())` even if the heartbeat failed.
    /// Cancelling this wait preserves task ownership and pending results. Call
    /// `join()` again to finish waiting, or drop the consumer to abort its tasks.
    pub async fn join(&self) -> Result<()> {
        let mut task = self.heartbeat_handle.lock().await;
        task.wait().await;
        self.shutdown();
        task_result(&mut task, "webhook heartbeat")
    }
}

impl Drop for GrpcWebhookConsumer {
    fn drop(&mut self) {
        self.shutdown();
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

// A local decision to stop dispatching leaves a readable response stream,
// even when a handler failed or a received frame could not be decoded.
enum StreamExit {
    Local(Result<()>),
    RemoteEof { during_shutdown: bool },
    TransportFailure(Error),
}

// Adapt the two typed entry points to the same optional reply as open_mixed.
// Notification-only streams can skip copying reply metadata before decoding.
trait StreamHandler: Send + Sync + 'static {
    const MAY_REPLY: bool = true;

    fn handle(&self, message: Message) -> impl Future<Output = Result<Option<Message>>> + Send;
}

struct Notifications<H>(H);

impl<H: NotificationHandler> StreamHandler for Notifications<H> {
    const MAY_REPLY: bool = false;

    async fn handle(&self, message: Message) -> Result<Option<Message>> {
        self.0.notify(message).await?;
        Ok(None)
    }
}

struct Requests<H>(H);

impl<H: RequestHandler> StreamHandler for Requests<H> {
    async fn handle(&self, message: Message) -> Result<Option<Message>> {
        self.0.handle_request(message).await.map(Some)
    }
}

impl<F, Fut> StreamHandler for F
where
    F: Fn(Message) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<Message>>> + Send,
{
    fn handle(&self, message: Message) -> impl Future<Output = Result<Option<Message>>> + Send {
        self(message)
    }
}

/// Stop reading when the set is full. A completed task still counts against
/// the limit until its result has been checked, so a serial handler failure
/// cannot release a slot for the next delivery.
fn spawn_stream_driver<H: StreamHandler>(
    mut stream: tonic::Streaming<PbCloudEvent>,
    reply_tx: mpsc::Sender<PbCloudEvent>,
    handler: Arc<H>,
    subscriptions: Arc<StreamSubscriptions>,
    options: GrpcConsumerOptions,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let shutdown = &subscriptions.control.shutdown;
        let config = Arc::clone(&subscriptions.control.channel.config);
        let options = Arc::new(options);
        let mut handlers = JoinSet::new();
        let mut reply_queued = false;
        let exit = loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break StreamExit::Local(Ok(())),
                Some(completed) = handlers.join_next(), if !handlers.is_empty() => {
                    if let Err(error) = handler_result(completed, &mut reply_queued) {
                        break StreamExit::Local(Err(error));
                    }
                }
                frame = stream.message(), if handlers.len() < options.max_concurrent_handlers() => {
                    let event = match frame {
                        Ok(Some(event)) => event,
                        Ok(None) => break StreamExit::RemoteEof {
                            during_shutdown: shutdown.is_cancelled(),
                        },
                        Err(status) => break StreamExit::TransportFailure(status.into()),
                    };
                    let metadata = if H::MAY_REPLY {
                        ReplyMetadata::from(&event)
                    } else {
                        ReplyMetadata::default()
                    };
                    match codec::decode_stream_frame(event, options.json_text_fallback()) {
                        Ok(Some(message)) => {
                            handlers.spawn(handle_one(
                                metadata,
                                message,
                                Arc::clone(&handler),
                                reply_tx.clone(),
                                Arc::clone(&config),
                                Arc::clone(&options),
                            ));
                        }
                        Ok(None) => debug!("received stream control frame"),
                        Err(error) => break StreamExit::Local(Err(error)),
                    }
                }
            }
        };

        // Stop the heartbeat and new subscriptions before draining outstanding
        // work. Dropping the consumer still aborts this task and its JoinSet.
        shutdown.cancel();
        let mut pending = Ok(());
        while let Some(completed) = handlers.join_next().await {
            pending = pending.and(handler_result(completed, &mut reply_queued));
        }
        // The last sender lets tonic finish the request body. Dropping the
        // response stream now could reset HTTP/2 before queued replies flush.
        drop(reply_tx);
        let result = match exit {
            StreamExit::Local(result) => {
                let result = result.and(pending);
                if reply_queued {
                    let flushed =
                        finish_replies(&mut stream, config.request_timeout(), options.group())
                            .await;
                    result.and(flushed)
                } else {
                    result
                }
            }
            // Never poll a terminated stream again. A specific handler
            // failure takes precedence over a generic disconnect.
            StreamExit::RemoteEof {
                during_shutdown: false,
            } if pending.is_ok() => subscriptions.check_stream_eof().await,
            StreamExit::RemoteEof { .. } => pending,
            StreamExit::TransportFailure(error) => Err(error),
        };
        subscriptions.stop_stream();
        result
    })
}

async fn finish_replies(
    stream: &mut tonic::Streaming<PbCloudEvent>,
    timeout: Duration,
    group: &str,
) -> Result<()> {
    let mut skipped_deliveries = 0u64;
    let result = tokio::time::timeout(timeout, async {
        while let Some(event) = stream.message().await? {
            // A late rejection still matters. Never dispatch another delivery.
            if !codec::check_stream_control(&event)? {
                skipped_deliveries += 1;
            }
        }
        Ok(())
    })
    .await;
    if skipped_deliveries > 0 {
        warn!(
            group,
            skipped_deliveries, "skipped gRPC deliveries during shutdown"
        );
    }
    result.map_err(|_| Error::Timeout(timeout))?
}

fn handler_result(
    completed: std::result::Result<Result<bool>, JoinError>,
    reply_queued: &mut bool,
) -> Result<()> {
    *reply_queued |= completed.map_err(|error| {
        Error::ChannelClosed(format!("gRPC message handler task failed: {error}"))
    })??;
    Ok(())
}

/// Return whether a reply was enqueued so shutdown knows when to drain.
/// A stalled peer must not leave a handler waiting forever for queue capacity.
async fn handle_one(
    metadata: ReplyMetadata,
    message: Message,
    handler: Arc<impl StreamHandler>,
    reply_tx: mpsc::Sender<PbCloudEvent>,
    config: Arc<GrpcConfig>,
    options: Arc<GrpcConsumerOptions>,
) -> Result<bool> {
    let Some(reply) = handler.handle(message).await? else {
        return Ok(false);
    };
    let event = build_reply(reply, metadata, &config, options.reply_producer_group())?;
    let timeout = config.request_timeout();
    tokio::time::timeout(timeout, reply_tx.send(event))
        .await
        .map_err(|_| Error::Timeout(timeout))?
        .map_err(|_| Error::ChannelClosed("gRPC reply channel closed".into()))?;
    Ok(true)
}

/// Only retain the current route and a fallback topic while the handler
/// owns the request. Keep the original protobuf attribute types.
#[derive(Default)]
pub(crate) struct ReplyMetadata {
    route: Vec<(String, PbCloudEventAttributeValue)>,
    #[cfg(feature = "cloud_events")]
    subject: Option<PbCloudEventAttributeValue>,
}

impl From<&PbCloudEvent> for ReplyMetadata {
    fn from(request: &PbCloudEvent) -> Self {
        use crate::common::metadata::{classify, WireAttribute};

        Self {
            route: request
                .attributes
                .iter()
                .filter(|(key, _)| classify(key) == WireAttribute::ReplyRoute)
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            #[cfg(feature = "cloud_events")]
            subject: request
                .attributes
                .get(crate::common::ProtocolKey::SUBJECT)
                .cloned(),
        }
    }
}

/// Encode the handler's message with the responder's credentials and the
/// current request's route. Only CloudEvent replies can omit the subject.
pub(crate) fn build_reply(
    reply: Message,
    metadata: ReplyMetadata,
    config: &GrpcConfig,
    producer_group: &str,
) -> Result<PbCloudEvent> {
    let mut event = encode_message(reply, config, producer_group)?;
    event.attributes.extend(metadata.route);
    #[cfg(feature = "cloud_events")]
    if let Some(subject) = metadata.subject {
        event
            .attributes
            .entry(crate::common::ProtocolKey::SUBJECT.into())
            .or_insert(subject);
    }
    codec::mark_as_reply(&mut event);
    Ok(event)
}

#[cfg(test)]
mod tests;
