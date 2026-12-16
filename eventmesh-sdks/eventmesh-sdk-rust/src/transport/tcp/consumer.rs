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

//! TCP consumer.
//!
//! [`TcpConsumer`] is constructed via [`crate::tcp::TcpClient`], which opens a
//! TCP connection, performs the HELLO handshake (role = sub), sends
//! `LISTEN_REQUEST`, and spawns the receive loop + heartbeat as background
//! tasks. Subscription changes use the same connection once LISTEN succeeds.
//!
//! See [`crate::tcp`] for the public client and consumer API.

use std::collections::{HashSet, VecDeque};
#[cfg(test)]
use std::future::Future;
use std::sync::Arc;

use tokio::sync::{watch, Mutex};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::config::{ConsumerOptions, TcpConfig};
use crate::error::{Error, Result, TcpReplayOperation};
use crate::handler::{check_handler, Handlers};
#[cfg(test)]
use crate::message::Message;
#[cfg(test)]
use crate::model::EventMeshMessage;
use crate::subscription::{DeliveryMode, DeliveryType, Subscription};
use crate::transport::task::{combine_cleanup_results, BackgroundTask};
use crate::transport::tcp::connection::{
    DeliveryFailure, InboundPackage, InboundQueue, TcpConnection, CHANNEL_CAPACITY,
};
use crate::transport::tcp::delivery::dispatch;
#[cfg(test)]
use crate::transport::tcp::delivery::inherit_request_metadata;
use crate::transport::tcp::frame::{Command, UserAgent};
use crate::transport::tcp::message;
use crate::{NotificationHandler, RequestHandler};

/// A long-lived TCP consumer whose background task owns its handlers.
///
/// Use [`crate::tcp::TcpClient::consumer`] for notifications,
/// [`crate::tcp::TcpClient::request_consumer`] for requests, or
/// [`crate::tcp::TcpClient::consumer_with_requests`] for both.
///
/// After reconnect, subscription changes resume when LISTEN and replay succeed.
/// The background tasks are stopped when the consumer is dropped or explicitly
/// via [`shutdown`](Self::shutdown) / [`join`](Self::join).
///
/// The Java Runtime's TCP cleaner can acknowledge an outstanding delivery
/// after three seconds, even when the message has a longer `ttl`. A handler
/// that fails after this point cannot rely on redelivery after reconnect.
///
/// The incoming command selects the handler. A missing handler stops the
/// consumer without an ACK or reconnect. Only `REQUEST_TO_CLIENT` sends a business reply.
/// Native replies require nonempty content. Whitespace is preserved.
/// A CloudEvent reply with no subject inherits the current request's topic.
/// CloudEvent replies require a valid URI reference as the source, a nonblank
/// subject, JSON data, and `datacontenttype = application/cloudevents+json`.
/// Integer extensions, including those inherited from a request, must fit in
/// `i32`. Use decimal strings for wider values. An unencodable reply stops the
/// consumer without sending a reply or ACK and without reconnecting.
#[must_use = "dropping the consumer stops TCP delivery"]
pub struct TcpConsumer {
    conn: Arc<TcpConnection>,
    shutdown: CancellationToken,
    subscriptions: Arc<Mutex<Vec<Subscription>>>,
    pending: watch::Sender<Pending>,
    only: Option<DeliveryType>,
    driver_handle: Mutex<BackgroundTask<Result<()>>>,
}

impl TcpConsumer {
    /// Connect to the EventMesh TCP endpoint, perform the HELLO handshake
    /// (role = sub), send `LISTEN_REQUEST`, and spawn the receive loop.
    ///
    /// The reconnect policy from the config controls automatic reconnection
    /// after I/O failures or failed deliveries (enabled by default). After a
    /// successful reconnect, the receive loop sends `LISTEN_REQUEST` before
    /// replaying the confirmed subscriptions.
    pub(crate) async fn connect(
        config: TcpConfig,
        options: &ConsumerOptions,
        handlers: Handlers<impl NotificationHandler, impl RequestHandler>,
    ) -> Result<Self> {
        options.validate()?;
        let user_agent = UserAgent::from_role(&config, options.group(), "sub")?;
        let conn = Arc::new(TcpConnection::connect(config, user_agent).await?);

        let shutdown = CancellationToken::new();
        let subscriptions = Arc::new(Mutex::new(Vec::new()));
        let pending = watch::Sender::new(Pending::None);

        // Send LISTEN_REQUEST and verify it succeeds.
        conn.control(message::listen()).await?;
        debug!("LISTEN ok, entering receive loop");

        // Take the inbound receiver (only available once).
        let inbound_rx = conn
            .take_inbound_rx()
            .await
            .ok_or_else(|| Error::Tcp("inbound receiver already taken".into()))?;

        // Take the reconnect-event receiver.
        let reconnect_rx = conn
            .take_reconnect_rx()
            .await
            .ok_or_else(|| Error::Tcp("reconnect receiver already taken".into()))?;

        // Spawn the receive-loop driver.
        let only = handlers.only();
        let driver_handle = spawn_driver(
            Arc::clone(&conn),
            inbound_rx,
            reconnect_rx,
            handlers,
            Arc::clone(&subscriptions),
            pending.clone(),
            shutdown.clone(),
        );

        Ok(Self {
            conn,
            shutdown,
            subscriptions,
            pending,
            only,
            driver_handle: Mutex::new(BackgroundTask::new(driver_handle)),
        })
    }

    /// Subscribe to one topic, recording it after the server confirms.
    ///
    /// Repeating the same subscription is idempotent. Changing an active
    /// topic's mode or delivery type requires [`Self::unsubscribe_all`] first.
    /// Existing topics continue receiving deliveries while a new topic waits
    /// for confirmation. Early pushes on the new topic wait for its response.
    /// Coordinate with every other session in the group. Runtime keeps the
    /// original settings until the last session leaves that topic.
    /// TCP broadcasts cannot be synchronous. A delivery type with no matching
    /// handler is rejected before sending the request. If a queued change is rejected,
    /// times out or is cancelled, its session closes. Reconnection restores
    /// only confirmed subscriptions. A call during reconnect can return
    /// [`Error::ChannelClosed`] until LISTEN and replay succeed on the new socket.
    pub async fn subscribe(&self, subscription: Subscription) -> Result<()> {
        subscription.validate()?;
        let mut subscriptions = self.subscriptions.lock().await;
        self.ensure_running()?;
        if subscription.delivery_mode == DeliveryMode::Broadcast
            && subscription.delivery_type == DeliveryType::Sync
        {
            return Err(Error::Unsupported(
                "TCP broadcasts do not support synchronous delivery".into(),
            ));
        }
        check_handler(self.only, subscription.delivery_type)?;
        // Java's session and group both keep the first item for a topic.
        if let Some(existing) = subscriptions
            .iter()
            .find(|item| item.topic == subscription.topic)
        {
            return if existing == &subscription {
                self.conn.ready_generation().await.map(|_| ())
            } else {
                Err(Error::Unsupported(
                    "cannot change an active TCP subscription without unsubscribe_all".into(),
                ))
            };
        }
        let package = message::subscribe(std::slice::from_ref(&subscription));
        let _change = PendingChange::start(
            &self.pending,
            Pending::Topics(HashSet::from([subscription.topic.clone()])),
        );
        self.conn.control(package).await?;
        subscriptions.push(subscription);
        Ok(())
    }

    /// Unsubscribe every topic on this TCP session.
    ///
    /// The Java Runtime ignores the unsubscribe body and clears the entire
    /// session. Failed requests keep local subscriptions available for replay.
    /// Rejection, timeout or cancellation of a queued request closes that
    /// session and applies the configured reconnect policy.
    /// A call during reconnect can return [`Error::ChannelClosed`] before replay starts.
    pub async fn unsubscribe_all(&self) -> Result<()> {
        let mut subscriptions = self.subscriptions.lock().await;
        self.ensure_running()?;
        if subscriptions.is_empty() {
            return Err(Error::InvalidArgument(
                "TCP consumer has no active subscriptions".into(),
            ));
        }
        let _change = PendingChange::start(&self.pending, Pending::All);
        self.conn.control(message::unsubscribe()).await?;
        subscriptions.clear();
        Ok(())
    }

    fn ensure_running(&self) -> Result<()> {
        if self.shutdown.is_cancelled() {
            return Err(Error::ChannelClosed("TCP consumer is shut down".into()));
        }
        Ok(())
    }

    /// Signal the receive-loop driver to stop.
    ///
    /// An active handler can finish. The driver waits up to one control
    /// timeout for its reply and ACK to flush locally on the original socket.
    /// [`Self::join`] reports a failure to finish that delivery.
    /// An idle socket gets up to 100 ms or the control timeout, whichever
    /// is shorter, to flush GOODBYE. Shutdown does not wait for a response.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Wait for shutdown and report terminal task or transport failures.
    ///
    /// A server redirect ends the session and reports the target in [`Error::TcpRedirect`].
    /// If reconnect attempts fail during connection or HELLO, [`Error::TcpReconnect`]
    /// preserves the last error unless a delivery or heartbeat failure takes precedence.
    /// If reconnect is disabled or exhausted, this returns the original
    /// [`Error::Server`] for a rejected push or the decoding error for a
    /// malformed push. A delivery with no matching handler returns
    /// [`Error::Unsupported`]. Local encoding failures return the original error.
    /// A reply exceeding the configured event size or the 4 MiB frame limit
    /// returns [`Error::InvalidArgument`]. Application errors wrapped with [`Error::handler`]
    /// retain their source. Only a successful LISTEN and complete subscription replay
    /// clear the failed socket's error and reset the retry budget.
    /// A rejected or timed-out subscription or LISTEN replay returns
    /// [`Error::TcpReplay`] with the [`TcpReplayOperation`] and underlying error.
    /// Concurrent driver and connection failures are both available in
    /// [`Error::Cleanup`]. If the socket closes
    /// during replay, recovery continues under the configured reconnect policy.
    /// A rejected heartbeat or two consecutive missing heartbeat responses
    /// trigger recovery. If recovery is disabled or exhausted, this returns
    /// [`Error::Server`] or [`Error::Timeout`] respectively.
    /// Cancelling this wait preserves task ownership and pending failures.
    /// Call `join()` again to finish waiting, or drop the consumer to abort.
    pub async fn join(&self) -> Result<()> {
        let mut driver = self.driver_handle.lock().await;
        let result = self.conn.join_driver(&mut driver).await;
        self.shutdown.cancel();
        result
    }
}

impl Drop for TcpConsumer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

// ---------------------------------------------------------------------------
// Receive-loop driver (spawned, not public)
// ---------------------------------------------------------------------------

/// Spawn the receive loop as a background task.
///
/// Dispatches deliveries to the matching handler and sends ACKs / replies.
/// On reconnect, sends LISTEN and replays the confirmed subscriptions.
/// Channel closure signals that the connection task has ended. Its result
/// carries the reason, including redirects and exhausted reconnects.
fn spawn_driver(
    conn: Arc<TcpConnection>,
    inbound_rx: Arc<InboundQueue>,
    mut reconnect_rx: watch::Receiver<u64>,
    handlers: Handlers<impl NotificationHandler, impl RequestHandler>,
    subscriptions: Arc<Mutex<Vec<Subscription>>>,
    pending: watch::Sender<Pending>,
    shutdown: CancellationToken,
) -> JoinHandle<Result<()>> {
    tokio::spawn(async move {
        let mut recovering_generation = None;
        let mut replays = JoinSet::new();
        let mut inbox = ConsumerInbox {
            inbound_rx,
            pending: pending.subscribe(),
            deferred: VecDeque::new(),
        };
        let mut result = loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    debug!("receive loop shutting down");
                    break Ok(());
                }

                // A replay must keep progressing even when the current handler
                // is slow or wants to change its own subscriptions.
                Some(result) = replays.join_next() => {
                    match replay_outcome(result, &conn).await {
                        Ok(Some(next)) => recovering_generation = Some(next),
                        Ok(None) => {}
                        Err(error) => break Err(error),
                    }
                }

                event = reconnect_rx.changed(), if replays.is_empty() => {
                    if event.is_err() {
                        break Ok(());
                    }
                    let generation = *reconnect_rx.borrow_and_update();
                    if recovering_generation.is_some_and(|minimum| generation < minimum)
                        || !conn.is_generation_active(generation).await
                    {
                        continue;
                    }
                    info!("connection reconnected, replaying subscriptions");
                    let confirmed = tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break Ok(()),
                        guard = subscriptions.clone().lock_owned() => guard,
                    };
                    inbox.deferred.retain(|(_, push)| push.generation == generation);
                    pending.send_replace(Pending::All);
                    recovering_generation = None;
                    let conn = conn.clone();
                    let pending = pending.clone();
                    let shutdown = shutdown.clone();
                    replays.spawn(async move {
                        // A handler may be waiting to acquire the control lock.
                        // Release it on shutdown even before that handler returns.
                        let result = tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => return (generation, Ok(())),
                            result = replay_subscriptions(&conn, &confirmed, generation, &pending) => result,
                        };
                        if result.is_ok() {
                            pending.send_replace(Pending::None);
                        }
                        (generation, result)
                    });
                }

                // The supervisor closes both channels on exit. Observe closure
                // through reconnect_rx so an in-flight replay can report errors.
                Some(delivery) = inbox.recv(), if recovering_generation.is_none() => {
                    let ack = match delivery.package.header.cmd {
                        Command::RequestToClient => Command::RequestToClientAck,
                        Command::AsyncMessageToClient => Command::AsyncMessageToClientAck,
                        Command::BroadcastMessageToClient => Command::BroadcastMessageToClientAck,
                        cmd => {
                            warn!(?cmd, "unexpected inbound command, ignoring");
                            continue;
                        }
                    };
                    if let Err(error) = dispatch(&delivery, &conn, &handlers, ack).await {
                        if let DeliveryFailure::Permanent(error) = error {
                            if conn.is_generation_active(delivery.generation).await {
                                break Err(error);
                            }
                            continue;
                        }
                        if shutdown.is_cancelled() {
                            break Err(error.into_error());
                        }
                        warn!(%error, "failed TCP delivery, closing its session without ACK");
                        recovering_generation = Some(conn.request_reconnect(delivery.generation, error).await);
                    }
                }
            }
        };

        shutdown.cancel();
        // Replay selects on shutdown, so a pending RPC is interrupted. Drain
        // its result instead of discarding a rejection that arrived while a
        // handler was running.
        while let Some(replay) = replays.join_next().await {
            let replay = replay_outcome(replay, &conn).await.map(|_| ());
            result = combine_cleanup_results(result, replay);
        }
        conn.shutdown().await;
        result
    })
}

/// A retired socket drops its pending RPC. The supervisor owns the original
/// error and the next attempt, even if shutdown races with the replay.
async fn replay_outcome(
    task: std::result::Result<(u64, Result<()>), JoinError>,
    conn: &TcpConnection,
) -> Result<Option<u64>> {
    let (generation, result) =
        task.map_err(|_| Error::ChannelClosed("TCP replay task failed".into()))?;
    match result {
        Ok(()) => Ok(None),
        Err(Error::TcpReplay { source, .. })
            if matches!(*source, Error::ChannelClosed(_))
                && !conn.is_generation_active(generation).await =>
        {
            Ok(Some(generation.wrapping_add(1)))
        }
        Err(error) => Err(error),
    }
}

/// The mutation mutex serializes changes. The receiver only needs to know
/// which topics still lack confirmation on the current socket.
enum Pending {
    None,
    All,
    Topics(HashSet<String>),
}

impl Pending {
    fn blocks(&self, topic: &str) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Topics(topics) => topics.contains(topic),
        }
    }
}

/// Dropping a queued mutation retires its socket before lifting the gate.
/// Dispatch checks that generation again before invoking an application.
struct PendingChange<'a>(&'a watch::Sender<Pending>);

impl<'a> PendingChange<'a> {
    fn start(sender: &'a watch::Sender<Pending>, change: Pending) -> Self {
        sender.send_replace(change);
        Self(sender)
    }
}

impl Drop for PendingChange<'_> {
    fn drop(&mut self) {
        self.0.send_replace(Pending::None);
    }
}

struct ConsumerInbox {
    inbound_rx: Arc<InboundQueue>,
    pending: watch::Receiver<Pending>,
    deferred: VecDeque<(String, InboundPackage)>,
}

impl ConsumerInbox {
    /// Keep FIFO within each topic, but let a confirmed topic bypass early
    /// pushes for a pending one. At capacity, leave backpressure to the
    /// bounded socket inbox, whose overflow retires the current generation.
    async fn recv(&mut self) -> Option<InboundPackage> {
        loop {
            {
                let pending = self.pending.borrow_and_update();
                if let Some(index) = self
                    .deferred
                    .iter()
                    .position(|(topic, _)| !pending.blocks(topic))
                {
                    return self.deferred.remove(index).map(|(_, delivery)| delivery);
                }
            }
            let delivery = tokio::select! {
                _ = self.pending.changed(), if !self.deferred.is_empty() => continue,
                delivery = self.inbound_rx.recv(), if self.deferred.len() < CHANNEL_CAPACITY => delivery?,
            };
            if self.deferred.is_empty() && matches!(*self.pending.borrow(), Pending::None) {
                return Some(delivery);
            }
            // A confirmation may have arrived at the same time as this push.
            // Consider the older pushes first, even if the gate is now open.
            // Leave malformed or unroutable frames to the normal decoder.
            let topic = message::delivery_topic(&delivery.package).unwrap_or_default();
            self.deferred.push_back((topic, delivery));
        }
    }
}

/// Replay a single generation under the same control lock as subscription RPCs.
async fn replay_subscriptions(
    conn: &TcpConnection,
    subscriptions: &[Subscription],
    generation: u64,
    pending: &watch::Sender<Pending>,
) -> Result<()> {
    conn.replay_listen(generation, subscriptions.len())
        .await
        .map_err(|source| Error::TcpReplay {
            operation: TcpReplayOperation::Listen,
            source: Box::new(source),
        })?;
    pending.send_replace(Pending::Topics(
        subscriptions
            .iter()
            .map(|item| item.topic.clone())
            .collect(),
    ));
    for item in subscriptions {
        let package = message::subscribe(std::slice::from_ref(item));
        conn.replay_control(package, generation)
            .await
            .map_err(|source| Error::TcpReplay {
                operation: TcpReplayOperation::Subscribe {
                    topic: item.topic.clone(),
                },
                source: Box::new(source),
            })?;
        pending.send_modify(|gate| {
            if let Pending::Topics(topics) = gate {
                topics.remove(&item.topic);
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::config::{ConsumerOptions, Endpoint, ReconnectPolicy, TcpConfig};
    use crate::subscription::{DeliveryType, Subscription};
    use crate::transport::tcp::codec::TcpCodec;
    use crate::transport::tcp::frame::{Command, Header, Package, PackageBody, RedirectInfo};

    use futures_util::{SinkExt, StreamExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::codec::Framed;

    struct NoopListener;
    impl NotificationHandler for NoopListener {
        async fn notify(&self, _: Message) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelled_join_preserves_tcp_driver_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());
            for (request, response) in [
                (Command::HelloRequest, Command::HelloResponse),
                (Command::ListenRequest, Command::ListenResponse),
            ] {
                let package = framed.next().await.unwrap().unwrap();
                assert_eq!(package.header.cmd, request);
                framed
                    .send(Package::new(Header::new(
                        response,
                        package.header.seq.unwrap(),
                    )))
                    .await
                    .unwrap();
            }
            while framed.next().await.is_some() {}
        });
        let consumer = TcpConsumer::connect(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_reconnect(ReconnectPolicy::default().with_enabled(false)),
            &ConsumerOptions::new("consumer"),
            Handlers::notifications(NoopListener),
        )
        .await
        .unwrap();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        *consumer.driver_handle.lock().await = BackgroundTask::new(tokio::spawn(async move {
            released.await.unwrap();
            Err(Error::Tcp("driver regression".into()))
        }));
        for _ in 0..2 {
            assert!(
                tokio::time::timeout(Duration::from_millis(20), consumer.join())
                    .await
                    .is_err()
            );
            consumer.shutdown();
        }
        release.send(()).unwrap();
        let reason = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .unwrap();
        assert!(matches!(reason, Err(Error::Tcp(message))
            if message.contains("driver regression")));
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }

    /// A listener failure must tear down the TCP session without ACKing the
    /// delivery so the server can redeliver it on a subsequent connection.
    struct FailingListener;
    impl NotificationHandler for FailingListener {
        async fn notify(&self, _: Message) -> Result<()> {
            Err(Error::handler(std::io::Error::other("listener failure")))
        }
    }

    #[derive(Clone, Copy)]
    enum HandlerFailure {
        Error,
        PanicBeforeFuture,
        PanicDuringPoll,
    }

    struct FailsOnce {
        calls: Arc<AtomicUsize>,
        failure: HandlerFailure,
    }

    impl RequestHandler for FailsOnce {
        fn handle_request(&self, request: Message) -> impl Future<Output = Result<Message>> + Send {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let failure = self.failure;
            if call == 0 && matches!(failure, HandlerFailure::PanicBeforeFuture) {
                panic!("handler panicked before returning its future");
            }
            async move {
                tokio::task::yield_now().await;
                if call == 0 {
                    match failure {
                        HandlerFailure::Error => {
                            return Err(Error::Tcp("listener failure".into()));
                        }
                        HandlerFailure::PanicBeforeFuture | HandlerFailure::PanicDuringPoll => {
                            std::panic::panic_any(String::from("handler panicked after yielding"));
                        }
                    }
                }
                Ok(request)
            }
        }
    }

    async fn confirm_request(
        framed: &mut Framed<TcpStream, TcpCodec>,
        request: Command,
        response: Command,
    ) -> Package {
        let package = framed.next().await.unwrap().unwrap();
        assert_eq!(package.header.cmd, request);
        framed
            .send(Package::new(Header::new(
                response,
                package.header.seq.clone().unwrap(),
            )))
            .await
            .unwrap();
        package
    }

    async fn shutdown_during_request(reply_body: String) -> (Result<()>, Vec<Command>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = Framed::new(stream, TcpCodec::new());
            for (request, response) in [
                (Command::HelloRequest, Command::HelloResponse),
                (Command::ListenRequest, Command::ListenResponse),
                (Command::SubscribeRequest, Command::SubscribeResponse),
            ] {
                confirm_request(&mut socket, request, response).await;
            }
            let request = message::build_message_package(
                &EventMeshMessage::new("orders", "request").unwrap(),
                Command::RequestToClient,
            )
            .unwrap();
            let seq = request.header.seq.clone();
            socket.send(request).await.unwrap();
            let mut commands = Vec::new();
            while let Some(frame) = socket.next().await {
                let header = frame.unwrap().header;
                if header.cmd == Command::RequestToClientAck {
                    assert_eq!(header.seq, seq);
                }
                if header.cmd != Command::ClientGoodbyeRequest {
                    commands.push(header.cmd);
                }
            }
            commands
        });
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handler = {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            move |_: Message| {
                started.notify_one();
                let release = Arc::clone(&release);
                let reply = EventMeshMessage::new("orders", &reply_body).unwrap();
                async move {
                    release.notified().await;
                    Ok(reply.into())
                }
            }
        };
        let consumer = TcpConsumer::connect(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_reconnect(ReconnectPolicy::default().with_enabled(false)),
            &ConsumerOptions::new("consumer"),
            Handlers::requests(handler),
        )
        .await
        .unwrap();
        consumer
            .subscribe(Subscription::new("orders").with_delivery_type(DeliveryType::Sync))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        consumer.shutdown();
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(3), async {
            (consumer.join().await, server.await.unwrap())
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn shutdown_flushes_in_flight_reply_before_ack() {
        let (result, commands) = shutdown_during_request("reply".into()).await;
        result.unwrap();
        assert_eq!(
            commands,
            [Command::ResponseToServer, Command::RequestToClientAck]
        );
    }

    #[tokio::test]
    async fn shutdown_reports_in_flight_reply_write_failure() {
        // An oversized reply fails encoding before either frame enters the queue.
        let (result, commands) = shutdown_during_request("x".repeat(4 * 1024 * 1024)).await;
        assert!(matches!(result, Err(Error::InvalidArgument(_))));
        assert!(commands.is_empty(), "failed reply must not be ACKed");
    }

    async fn assert_handler_failure_recovers(failure: HandlerFailure) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (deliver_tx, deliver_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut first = Framed::new(stream, TcpCodec::new());
            for (request, response) in [
                (Command::HelloRequest, Command::HelloResponse),
                (Command::ListenRequest, Command::ListenResponse),
            ] {
                confirm_request(&mut first, request, response).await;
            }
            let mut subscriptions = Vec::new();
            for _ in 0..2 {
                let package = confirm_request(
                    &mut first,
                    Command::SubscribeRequest,
                    Command::SubscribeResponse,
                )
                .await;
                let PackageBody::Subscription(subscription) = package.body else {
                    panic!("expected subscription body");
                };
                subscriptions.push(serde_json::to_value(subscription).unwrap());
            }
            // Wait until subscribe() has recorded both confirmed subscriptions.
            deliver_rx.await.unwrap();

            let mut delivery = message::build_message_package(
                &EventMeshMessage::new("orders", "failed delivery").unwrap(),
                Command::RequestToClient,
            )
            .unwrap();
            delivery.header.seq = Some("failed".into());
            let mut stale = message::build_message_package(
                &EventMeshMessage::new("orders", "old session delivery").unwrap(),
                Command::AsyncMessageToClient,
            )
            .unwrap();
            stale.header.seq = Some("stale".into());
            first.feed(delivery.clone()).await.unwrap();
            first.feed(stale).await.unwrap();
            SinkExt::<Package>::flush(&mut first).await.unwrap();
            match first.next().await {
                None | Some(Err(_)) => {}
                Some(Ok(package)) => panic!(
                    "a failed handler must close its session without reply or ACK: {package:?}"
                ),
            }

            let (stream, _) = listener.accept().await.unwrap();
            let mut second = Framed::new(stream, TcpCodec::new());
            confirm_request(&mut second, Command::HelloRequest, Command::HelloResponse).await;
            confirm_request(&mut second, Command::ListenRequest, Command::ListenResponse).await;
            for expected in subscriptions {
                let replay = confirm_request(
                    &mut second,
                    Command::SubscribeRequest,
                    Command::SubscribeResponse,
                )
                .await;
                let PackageBody::Subscription(subscription) = replay.body else {
                    panic!("expected replayed subscription body");
                };
                assert_eq!(serde_json::to_value(subscription).unwrap(), expected);
            }
            // Simulate Runtime redelivery only after the new session is ready.
            second.send(delivery).await.unwrap();
            let reply = second.next().await.unwrap().unwrap();
            assert_eq!(reply.header.cmd, Command::ResponseToServer);
            let ack = second.next().await.unwrap().unwrap();
            assert_eq!(ack.header.cmd, Command::RequestToClientAck);
            assert_eq!(ack.header.seq.as_deref(), Some("failed"));

            let mut next = message::build_message_package(
                &EventMeshMessage::new("audit", "new delivery").unwrap(),
                Command::AsyncMessageToClient,
            )
            .unwrap();
            next.header.seq = Some("next".into());
            second.send(next).await.unwrap();
            let ack = second.next().await.unwrap().unwrap();
            assert_eq!(ack.header.cmd, Command::AsyncMessageToClientAck);
            assert_eq!(ack.header.seq.as_deref(), Some("next"));
            second
        });

        let calls = Arc::new(AtomicUsize::new(0));
        let consumer = TcpConsumer::connect(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_reconnect(
                    ReconnectPolicy::default()
                        .with_initial_backoff(Duration::from_millis(20))
                        .with_max_backoff(Duration::from_millis(20))
                        .with_max_retries(3),
                )
                .with_control_timeout(Duration::from_secs(3))
                .with_heartbeat_interval(Duration::from_secs(60)),
            &ConsumerOptions::new("g"),
            Handlers::both(
                {
                    let calls = Arc::clone(&calls);
                    move |_: Message| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        async { Ok(()) }
                    }
                },
                FailsOnce {
                    calls: Arc::clone(&calls),
                    failure,
                },
            ),
        )
        .await
        .unwrap();
        consumer
            .subscribe(Subscription::new("orders").with_delivery_type(DeliveryType::Sync))
            .await
            .unwrap();
        consumer
            .subscribe(Subscription::new("audit"))
            .await
            .unwrap();
        deliver_tx.send(()).unwrap();

        let _server_connection = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("handler failure must reconnect and replay subscriptions")
            .unwrap();
        assert!(consumer.conn.is_active());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            3,
            "stale frames must be discarded"
        );
        assert_eq!(consumer.subscriptions.lock().await.len(), 2);
        consumer.shutdown();
        let reason = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .expect("consumer must still shut down cleanly");
        assert!(matches!(reason, Ok(())));
    }

    #[tokio::test]
    async fn handler_panic_before_future_reconnects_and_replays_subscriptions() {
        assert_handler_failure_recovers(HandlerFailure::PanicBeforeFuture).await;
    }

    #[tokio::test]
    async fn handler_panic_during_poll_reconnects_and_replays_subscriptions() {
        assert_handler_failure_recovers(HandlerFailure::PanicDuringPoll).await;
    }

    #[tokio::test]
    async fn handler_error_reconnects_and_replays_subscriptions() {
        assert_handler_failure_recovers(HandlerFailure::Error).await;
    }

    #[tokio::test]
    async fn late_handler_failure_keeps_replacement_session() {
        reconnect_during_handler(false).await;
    }

    #[tokio::test]
    async fn full_old_inbox_does_not_disconnect_new_generation() {
        reconnect_during_handler(true).await;
    }

    async fn reconnect_during_handler(fill_inbox: bool) {
        struct BlockedFailure {
            calls: Arc<AtomicUsize>,
            started: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            release: Mutex<tokio::sync::oneshot::Receiver<()>>,
        }

        impl NotificationHandler for BlockedFailure {
            async fn notify(&self, _: Message) -> Result<()> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.started.lock().await.take().unwrap().send(()).unwrap();
                    (&mut *self.release.lock().await).await.unwrap();
                    return Err(Error::Tcp("failure after I/O reconnect".into()));
                }
                Ok(())
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let (reconnected_tx, reconnected_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut first = Framed::new(stream, TcpCodec::new());
            confirm_request(&mut first, Command::HelloRequest, Command::HelloResponse).await;
            confirm_request(&mut first, Command::ListenRequest, Command::ListenResponse).await;
            confirm_request(
                &mut first,
                Command::SubscribeRequest,
                Command::SubscribeResponse,
            )
            .await;
            let delivery = message::build_message_package(
                &EventMeshMessage::new("orders", "payload").unwrap(),
                Command::AsyncMessageToClient,
            )
            .unwrap();
            first.send(delivery.clone()).await.unwrap();
            started_rx.await.unwrap();
            if fill_inbox {
                // The blocked handler leaves the queue full. One additional
                // push must retire only this socket, with no ACK.
                for _ in 0..=crate::transport::tcp::connection::CHANNEL_CAPACITY {
                    first.feed(delivery.clone()).await.unwrap();
                }
                SinkExt::<Package>::flush(&mut first).await.unwrap();
                assert!(first.next().await.is_none());
            } else {
                drop(first);
            }

            // An I/O reconnect completes while the original handler is blocked.
            let (stream, _) = listener.accept().await.unwrap();
            let mut second = Framed::new(stream, TcpCodec::new());
            confirm_request(&mut second, Command::HelloRequest, Command::HelloResponse).await;
            reconnected_tx.send(()).unwrap();
            // The late failure belongs to the retired socket. It must neither
            // close this healthy replacement nor ACK the old delivery here.
            let listen = second.next().await.unwrap().unwrap();
            assert_eq!(listen.header.cmd, Command::ListenRequest);
            // Runtime may push on the replacement before confirming LISTEN.
            // The new delivery must survive replay, even after an overflow.
            let mut fresh = delivery;
            fresh.header.seq = Some("fresh".into());
            second.feed(fresh.clone()).await.unwrap();
            second
                .send(message::ack(Command::ListenResponse, &listen))
                .await
                .unwrap();
            confirm_request(
                &mut second,
                Command::SubscribeRequest,
                Command::SubscribeResponse,
            )
            .await;
            let ack = second.next().await.unwrap().unwrap();
            assert_eq!(ack.header.cmd, Command::AsyncMessageToClientAck);
            assert_eq!(ack.header.seq, fresh.header.seq);
            second
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let consumer = TcpConsumer::connect(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_reconnect(
                    ReconnectPolicy::default()
                        .with_initial_backoff(Duration::from_millis(20))
                        .with_max_backoff(Duration::from_millis(20)),
                )
                .with_control_timeout(Duration::from_secs(3))
                .with_heartbeat_interval(Duration::from_secs(60)),
            &ConsumerOptions::new("g"),
            Handlers::notifications(BlockedFailure {
                calls: Arc::clone(&calls),
                started: Mutex::new(Some(started_tx)),
                release: Mutex::new(release_rx),
            }),
        )
        .await
        .unwrap();
        consumer
            .subscribe(Subscription::new("orders"))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            reconnected_rx.await.unwrap();
            while !consumer.conn.is_active() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("I/O reconnect must finish while the handler is blocked");
        // HELLO completed, but the blocked handler still prevents replay and LISTEN.
        // Waiting for that handler here would deadlock a call from the handler itself.
        tokio::time::timeout(Duration::from_secs(1), async {
            for result in [
                consumer.subscribe(Subscription::new("orders")).await,
                consumer.subscribe(Subscription::new("new-topic")).await,
                consumer.unsubscribe_all().await,
            ] {
                assert!(matches!(result, Err(Error::ChannelClosed(_))), "{result:?}");
            }
        })
        .await
        .expect("subscription control must not wait for a suspended handler");
        release_tx.send(()).unwrap();
        let _server_connection = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("late failure must recover on the existing replacement session")
            .unwrap();
        consumer
            .subscribe(Subscription::new("orders"))
            .await
            .expect("duplicate subscribe must succeed after replay and LISTEN");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        consumer.shutdown();
        tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .expect("recovered consumer must finish shutdown")
            .expect("failure on the retired socket must not fail shutdown");
    }

    /// A reply that fails the TCP CloudEvents compatibility check must not ACK
    /// the request or leave the session accepting deliveries.
    #[cfg(feature = "cloud_events")]
    struct ReplyEncodingFailingListener;

    #[cfg(feature = "cloud_events")]
    impl RequestHandler for ReplyEncodingFailingListener {
        async fn handle_request(&self, _: Message) -> Result<Message> {
            use cloudevents::{EventBuilder, EventBuilderV10};

            let reply = EventBuilderV10::new()
                .id("reply")
                .source("urn:test")
                .ty("reply")
                .subject("topic")
                .data("text/plain", "reply")
                .build()
                .unwrap();
            Ok(Message::CloudEvent(reply))
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn public_message_preserves_cloud_event_protocol() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("event-1")
            .source("urn:test")
            .ty("orders.created")
            .subject("orders")
            .data("application/cloudevents+json", serde_json::json!("created"))
            .build()
            .expect("build event");
        let package =
            message::build_cloud_event_package(&event, Command::AsyncMessageToClient).unwrap();
        let decoded = message::decode_message(&package).expect("decode message");
        match decoded {
            Message::CloudEvent(decoded) => {
                use cloudevents::AttributesReader;
                assert_eq!(decoded.id(), "event-1");
                assert_eq!(decoded.subject(), Some("orders"));
                assert!(decoded.data().is_some());
            }
            other => panic!("expected CloudEvent, got {other:?}"),
        }
    }

    async fn failing_handler_consumer(reconnect: ReconnectPolicy) -> (TcpConsumer, TcpListener) {
        let delivery = message::build_message_package(
            &EventMeshMessage::new("topic", "payload").unwrap(),
            Command::AsyncMessageToClient,
        )
        .unwrap();
        consume_failed_delivery(reconnect, delivery).await
    }

    async fn consume_failed_delivery(
        reconnect: ReconnectPolicy,
        delivery: Package,
    ) -> (TcpConsumer, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());

            let hello = framed.next().await.unwrap().unwrap();
            assert_eq!(hello.header.cmd, Command::HelloRequest);
            framed
                .send(Package::new(Header::new(
                    Command::HelloResponse,
                    "hello-seq",
                )))
                .await
                .unwrap();

            let listen = framed.next().await.unwrap().unwrap();
            assert_eq!(listen.header.cmd, Command::ListenRequest);
            framed
                .send(Package::new(Header::new(
                    Command::ListenResponse,
                    listen.header.seq.clone().unwrap_or_default(),
                )))
                .await
                .unwrap();

            framed.send(delivery).await.unwrap();

            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match framed.next().await {
                        Some(Ok(pkg)) if pkg.header.cmd == Command::ClientGoodbyeRequest => {}
                        Some(Ok(pkg)) => {
                            panic!(
                                "failed delivery must not be acknowledged, got {:?}",
                                pkg.header.cmd
                            )
                        }
                        Some(Err(_)) | None => break,
                    }
                }
            })
            .await
            .expect("failed delivery should close the TCP connection promptly");
            listener
        });

        let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
            .with_reconnect(reconnect)
            .with_control_timeout(Duration::from_secs(3))
            .with_heartbeat_interval(Duration::from_secs(60));
        let consumer = TcpConsumer::connect(
            config,
            &ConsumerOptions::new("g"),
            Handlers::notifications(FailingListener),
        )
        .await
        .expect("connect");

        let listener = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("failed delivery must close the old socket without requiring join")
            .unwrap();
        (consumer, listener)
    }

    #[tokio::test]
    async fn rejected_push_preserves_the_server_error_without_ack() {
        let mut header = Header::new(Command::AsyncMessageToClient, "rejected");
        header.code = 1;
        header.desc = Some("conversion failed".into());
        let (consumer, _listener) = consume_failed_delivery(
            ReconnectPolicy::default().with_enabled(false),
            Package::new(header),
        )
        .await;
        let error = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&error, Error::Server { code: 1, message } if message == "conversion failed"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn malformed_delivery_preserves_the_decode_error_without_ack() {
        let mut header = Header::new(Command::AsyncMessageToClient, "broken");
        header.set_property("protocoltype", "eventmeshmessage");
        let delivery = Package::new(header).with_body(PackageBody::Text("{".into()));
        let (consumer, _listener) =
            consume_failed_delivery(ReconnectPolicy::default().with_enabled(false), delivery).await;
        let error = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&error, Error::Codec(source) if source.is_eof()),
            "{error}"
        );
    }

    #[tokio::test]
    async fn listener_error_stops_without_ack_when_reconnect_disabled() {
        let (consumer, _listener) =
            failing_handler_consumer(ReconnectPolicy::default().with_enabled(false)).await;
        let reason = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .expect("disabled reconnect must stop the consumer");
        assert!(matches!(reason, Err(Error::Handler(source)) if source.is::<std::io::Error>()));
        assert!(
            !consumer.conn.is_active(),
            "listener failure must stop the connection I/O task without requiring join"
        );
    }

    fn short_reconnect_policy() -> ReconnectPolicy {
        ReconnectPolicy::default()
            .with_max_retries(2)
            .with_initial_backoff(Duration::from_millis(20))
            .with_max_backoff(Duration::from_millis(20))
    }

    const HEARTBEAT_TIMEOUT: Duration = Duration::from_millis(200);

    async fn heartbeat_session(
        policy: ReconnectPolicy,
    ) -> (TcpConsumer, TcpListener, Framed<TcpStream, TcpCodec>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
        let config = TcpConfig::new(endpoint)
            .with_reconnect(policy)
            .with_control_timeout(HEARTBEAT_TIMEOUT)
            .with_heartbeat_interval(Duration::from_millis(20));
        let options = ConsumerOptions::new("g");
        let (consumer, socket) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                TcpConsumer::connect(config, &options, Handlers::notifications(NoopListener)),
                async {
                    let mut socket =
                        Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
                    confirm_request(&mut socket, Command::HelloRequest, Command::HelloResponse)
                        .await;
                    confirm_request(&mut socket, Command::ListenRequest, Command::ListenResponse)
                        .await;
                    socket
                }
            )
        })
        .await
        .expect("heartbeat test handshake timed out");
        (consumer.unwrap(), listener, socket)
    }

    async fn next_heartbeat(socket: &mut Framed<TcpStream, TcpCodec>) -> String {
        let frame = tokio::time::timeout(Duration::from_secs(3), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(frame.header.cmd, Command::HeartbeatRequest);
        frame.header.seq.unwrap()
    }

    async fn reject_heartbeat(socket: &mut Framed<TcpStream, TcpCodec>, seq: String) {
        let mut rejection = Header::new(Command::HeartbeatResponse, seq);
        rejection.code = 1;
        rejection.desc = Some("heartbeat rejected".into());
        socket.send(Package::new(rejection)).await.unwrap();
    }

    #[tokio::test]
    async fn rejected_heartbeat_reconnects_and_restores_listen() {
        let (consumer, listener, mut socket) = heartbeat_session(short_reconnect_policy()).await;
        let seq = next_heartbeat(&mut socket).await;
        reject_heartbeat(&mut socket, seq).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            assert!(socket.next().await.is_none());
            let mut second = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
            confirm_request(&mut second, Command::HelloRequest, Command::HelloResponse).await;
            confirm_request(&mut second, Command::ListenRequest, Command::ListenResponse).await;
            confirm_request(
                &mut second,
                Command::HeartbeatRequest,
                Command::HeartbeatResponse,
            )
            .await;
            consumer.shutdown();
            consumer.join().await.unwrap();
        })
        .await
        .expect("heartbeat rejection should retire the socket and trigger replay");
    }

    #[tokio::test]
    async fn hello_without_listen_does_not_restore_the_retry_budget() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (consumer, listener, mut first) =
                heartbeat_session(short_reconnect_policy().with_max_retries(1)).await;
            let seq = next_heartbeat(&mut first).await;
            reject_heartbeat(&mut first, seq).await;

            let mut second = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
            confirm_request(&mut second, Command::HelloRequest, Command::HelloResponse).await;
            let replay = second.next().await.unwrap().unwrap();
            assert_eq!(replay.header.cmd, Command::ListenRequest);
            drop(second);

            tokio::select! {
                result = consumer.join() => assert!(matches!(result,
                    Err(Error::Server { code: 1, message }) if message == "heartbeat rejected"
                )),
                _ = listener.accept() => panic!("unexpected second retry before LISTEN succeeded"),
            }
        })
        .await
        .expect("a failed replay must consume the last attempt");
    }

    #[tokio::test]
    async fn listen_with_unconfirmed_subscriptions_does_not_reset_the_retry_budget() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (consumer, listener, mut first) =
                heartbeat_session(short_reconnect_policy().with_max_retries(1)).await;
            let (subscribed, _) = tokio::join!(
                consumer.subscribe(Subscription::new("orders")),
                confirm_request(&mut first, Command::SubscribeRequest, Command::SubscribeResponse),
            );
            subscribed.unwrap();
            let seq = next_heartbeat(&mut first).await;
            reject_heartbeat(&mut first, seq).await;

            let mut second = accept_consumer(&listener).await;
            let replay = second.next().await.unwrap().unwrap();
            assert_eq!(replay.header.cmd, Command::SubscribeRequest);
            drop(second);
            tokio::select! {
                result = consumer.join() => assert!(matches!(result,
                    Err(Error::Server { code: 1, message }) if message == "heartbeat rejected"
                )),
                _ = listener.accept() => panic!("unexpected retry before the final subscription ACK"),
            }
        }).await.expect("partial replay must consume the last attempt");
    }

    #[tokio::test]
    async fn successful_listen_restores_the_retry_budget() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (consumer, listener, mut socket) =
                heartbeat_session(short_reconnect_policy().with_max_retries(1)).await;
            for _ in 0..2 {
                drop(socket);
                socket = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
                confirm_request(&mut socket, Command::HelloRequest, Command::HelloResponse).await;
                confirm_request(&mut socket, Command::ListenRequest, Command::ListenResponse).await;
            }
            consumer.shutdown();
            consumer.join().await.unwrap();
        })
        .await
        .expect("each successful LISTEN must allow a fresh recovery");
    }

    #[tokio::test]
    async fn rejected_heartbeat_retains_server_status_without_recovery() {
        for policy in [
            ReconnectPolicy::default().with_enabled(false),
            short_reconnect_policy().with_max_retries(0),
        ] {
            let (consumer, _listener, mut socket) = heartbeat_session(policy).await;
            let seq = next_heartbeat(&mut socket).await;
            reject_heartbeat(&mut socket, seq).await;
            let result = tokio::time::timeout(Duration::from_secs(3), consumer.join())
                .await
                .unwrap();
            assert!(matches!(result, Err(Error::Server { code: 1, message })
                if message == "heartbeat rejected"));
        }
    }

    async fn reject_heartbeat_during_replay(command: Command) -> (TcpConsumer, TcpListener) {
        let (consumer, listener, mut first) = heartbeat_session(short_reconnect_policy()).await;
        if command == Command::SubscribeRequest {
            let (result, _) = tokio::join!(
                consumer.subscribe(Subscription::new("orders")),
                confirm_request(
                    &mut first,
                    Command::SubscribeRequest,
                    Command::SubscribeResponse
                ),
            );
            result.unwrap();
        }
        drop(first);
        let mut second = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
        confirm_request(&mut second, Command::HelloRequest, Command::HelloResponse).await;
        if command == Command::SubscribeRequest {
            confirm_request(&mut second, Command::ListenRequest, Command::ListenResponse).await;
        }
        let replay = second.next().await.unwrap().unwrap();
        assert_eq!(replay.header.cmd, command);
        // Leave the replay RPC pending when the heartbeat retires its socket.
        let seq = next_heartbeat(&mut second).await;
        reject_heartbeat(&mut second, seq).await;
        assert!(second.next().await.is_none());
        (consumer, listener)
    }

    #[tokio::test]
    async fn heartbeat_failure_during_subscribe_replay_recovers_on_the_next_socket() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (consumer, listener) =
                reject_heartbeat_during_replay(Command::SubscribeRequest).await;
            let (socket, _) = tokio::select! {
                result = listener.accept() => result.unwrap(),
                result = consumer.join() => panic!("replay stopped recovery: {result:?}"),
            };
            let mut third = Framed::new(socket, TcpCodec::new());
            for (request, response) in [
                (Command::HelloRequest, Command::HelloResponse),
                (Command::ListenRequest, Command::ListenResponse),
                (Command::SubscribeRequest, Command::SubscribeResponse),
            ] {
                confirm_request(&mut third, request, response).await;
            }
            consumer
                .subscribe(Subscription::new("orders"))
                .await
                .unwrap();
            consumer.shutdown();
            consumer.join().await.unwrap();
        })
        .await
        .expect("recovery must replay the subscription and LISTEN on the third socket");
    }

    #[tokio::test]
    async fn shutdown_interrupts_heartbeat_recovery_after_a_lost_replay() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (consumer, listener) = reject_heartbeat_during_replay(Command::ListenRequest).await;
            let mut third = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
            let hello = third.next().await.unwrap().unwrap();
            assert_eq!(hello.header.cmd, Command::HelloRequest);
            consumer.shutdown();
            consumer.join().await.unwrap();
            assert!(third.next().await.is_none());
        })
        .await
        .expect("shutdown must interrupt a pending reconnect handshake");
    }

    #[tokio::test]
    async fn heartbeat_failure_during_listen_replay_survives_retry_exhaustion() {
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            let (consumer, listener) = reject_heartbeat_during_replay(Command::ListenRequest).await;
            drop(listener);
            consumer.join().await
        })
        .await
        .expect("reconnect attempts must finish");
        assert!(
            matches!(&result, Err(Error::Server { code: 1, message })
            if message == "heartbeat rejected"),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn only_consecutive_missed_heartbeats_close_the_socket() {
        let policy = ReconnectPolicy::default().with_enabled(false);
        let (consumer, _listener, mut socket) = heartbeat_session(policy).await;
        // The first response arrives late. A timely second response resets
        // the miss count, and a late rejection cannot retire this session.
        let first = next_heartbeat(&mut socket).await;
        let second = next_heartbeat(&mut socket).await;
        reject_heartbeat(&mut socket, first).await;
        socket
            .send(Package::new(Header::new(
                Command::HeartbeatResponse,
                second,
            )))
            .await
            .unwrap();

        // The third and fourth probes both expire. A stale success cannot
        // stand in for the missing fourth response.
        let third = next_heartbeat(&mut socket).await;
        let _fourth = next_heartbeat(&mut socket).await;
        socket
            .send(Package::new(Header::new(Command::HeartbeatResponse, third)))
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .unwrap();
        assert!(matches!(result, Err(Error::Timeout(HEARTBEAT_TIMEOUT))));
        assert!(socket.next().await.is_none(), "unexpected fifth heartbeat");
    }

    #[tokio::test]
    async fn missing_protocol_survives_reconnect_exhaustion_without_ack() {
        let delivery = Package::new(Header::new(Command::AsyncMessageToClient, "untagged"))
            .with_body(PackageBody::Text(
                r#"{"topic":"orders","body":"payload"}"#.into(),
            ));
        let (consumer, listener) =
            consume_failed_delivery(short_reconnect_policy(), delivery).await;
        drop(listener);
        let error = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&error, Error::Protocol { transport: "tcp", message } if message.contains("protocoltype")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn redirect_during_reconnect_hello_stops_before_another_retry() {
        let (consumer, listener, socket) = heartbeat_session(short_reconnect_policy()).await;
        drop(socket);
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut socket = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
            assert_eq!(
                socket.next().await.unwrap().unwrap().header.cmd,
                Command::HelloRequest
            );
            let mut header = Header::new(Command::RedirectToClient, "redirect");
            header.seq = None;
            let target = RedirectInfo {
                ip: "10.0.0.8".into(),
                port: 10001,
            };
            socket
                .send(Package::new(header).with_body(PackageBody::RedirectInfo(target)))
                .await
                .unwrap();
            tokio::select! {
                result = consumer.join() => assert!(matches!(result,
                    Err(Error::TcpRedirect { ip, port: 10001 }) if ip == "10.0.0.8"
                )),
                _ = listener.accept() => panic!("a redirect must terminate recovery"),
            }
        })
        .await
        .expect("a redirect during HELLO must end the session");
    }

    #[tokio::test]
    async fn reconnect_exhaustion_retains_the_last_hello_rejection() {
        let (consumer, listener, socket) = heartbeat_session(short_reconnect_policy()).await;
        drop(socket);
        let error = tokio::time::timeout(Duration::from_secs(3), async {
            for code in [1, 2] {
                let mut socket = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
                let hello = socket.next().await.unwrap().unwrap();
                assert_eq!(hello.header.cmd, Command::HelloRequest);
                let mut rejection = Header::new(Command::HelloResponse, hello.header.seq.unwrap());
                rejection.code = code;
                rejection.desc = Some(format!("rejection {code}"));
                socket.send(Package::new(rejection)).await.unwrap();
            }
            consumer.join().await.unwrap_err()
        })
        .await
        .expect("two rejected handshakes must exhaust the retry budget");
        let Error::TcpReconnect {
            attempts: 2,
            source,
        } = &error
        else {
            panic!("unexpected reconnect error: {error}");
        };
        assert_eq!(
            std::error::Error::source(&error).unwrap().to_string(),
            source.to_string()
        );
        assert!(
            matches!(source.as_ref(), Error::Server { code: 2, message } if message == "rejection 2")
        );
    }

    #[tokio::test]
    async fn reconnect_exhaustion_retains_the_connection_error_chain() {
        let (consumer, listener, socket) = heartbeat_session(short_reconnect_policy()).await;
        drop(listener);
        drop(socket);
        let error = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            matches!(&error, Error::TcpReconnect { attempts: 2, source } if matches!(source.as_ref(), Error::Io(_)))
        );
        let source = std::error::Error::source(&error).unwrap();
        assert!(source.source().unwrap().is::<std::io::Error>());
    }

    #[tokio::test]
    async fn listener_error_stops_when_reconnect_attempts_are_exhausted() {
        let (consumer, listener) = failing_handler_consumer(short_reconnect_policy()).await;
        drop(listener);
        let reason = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .expect("exhausted reconnect must stop the consumer");
        assert!(matches!(reason, Err(Error::Handler(source)) if source.is::<std::io::Error>()));
    }

    #[tokio::test]
    async fn shutdown_cancels_handler_failure_reconnect_backoff() {
        let (consumer, _listener) = failing_handler_consumer(
            ReconnectPolicy::default()
                .with_initial_backoff(Duration::from_secs(60))
                .with_max_backoff(Duration::from_secs(60)),
        )
        .await;
        consumer.shutdown();
        let reason = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .expect("shutdown must interrupt reconnect backoff");
        assert!(matches!(reason, Ok(())));
        assert!(!consumer.conn.is_active());
    }

    #[cfg(feature = "cloud_events")]
    #[tokio::test]
    async fn reply_encoding_error_closes_tcp_connection_without_ack() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());

            let hello = framed.next().await.unwrap().unwrap();
            assert_eq!(hello.header.cmd, Command::HelloRequest);
            framed
                .send(Package::new(Header::new(
                    Command::HelloResponse,
                    "hello-seq",
                )))
                .await
                .unwrap();

            let listen = framed.next().await.unwrap().unwrap();
            assert_eq!(listen.header.cmd, Command::ListenRequest);
            framed
                .send(Package::new(Header::new(
                    Command::ListenResponse,
                    listen.header.seq.clone().unwrap_or_default(),
                )))
                .await
                .unwrap();

            use cloudevents::{EventBuilder, EventBuilderV10};
            let request = EventBuilderV10::new()
                .id("request")
                .source("urn:test")
                .ty("request")
                .subject("topic")
                .data("application/cloudevents+json", serde_json::json!("payload"))
                .build()
                .unwrap();
            let delivery =
                message::build_cloud_event_package(&request, Command::RequestToClient).unwrap();
            framed.send(delivery).await.unwrap();

            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    match framed.next().await {
                        Some(Ok(pkg)) if pkg.header.cmd == Command::ClientGoodbyeRequest => {}
                        Some(Ok(pkg)) => {
                            panic!(
                                "reply encoding failure must not send a reply or ACK; got {:?}",
                                pkg.header.cmd
                            )
                        }
                        Some(Err(_)) | None => break,
                    }
                }
            })
            .await
            .expect("reply encoding failure should close the TCP connection promptly");
        });

        let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
            .with_reconnect(ReconnectPolicy::default().with_enabled(false))
            .with_control_timeout(Duration::from_secs(3))
            .with_heartbeat_interval(Duration::from_secs(60));
        let consumer = TcpConsumer::connect(
            config,
            &ConsumerOptions::new("g"),
            Handlers::requests(ReplyEncodingFailingListener),
        )
        .await
        .expect("connect");

        server.await.unwrap();
        assert!(
            !consumer.conn.is_active(),
            "reply encoding failure must stop the connection I/O task without requiring join"
        );
        assert!(matches!(
            consumer.join().await,
            Err(Error::InvalidMessage(_))
        ));
    }

    async fn accept_consumer(listener: &TcpListener) -> Framed<TcpStream, TcpCodec> {
        let mut socket = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
        confirm_request(&mut socket, Command::HelloRequest, Command::HelloResponse).await;
        confirm_request(&mut socket, Command::ListenRequest, Command::ListenResponse).await;
        socket
    }

    #[tokio::test]
    async fn single_handler_rejects_incompatible_subscriptions_and_never_acks_mismatched_pushes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
        let client = crate::tcp::TcpClient::new(TcpConfig::new(endpoint)).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            for (kind, incompatible, cmd) in [
                (
                    DeliveryType::Async,
                    DeliveryType::Sync,
                    Command::RequestToClient,
                ),
                (
                    DeliveryType::Sync,
                    DeliveryType::Async,
                    Command::AsyncMessageToClient,
                ),
                (
                    DeliveryType::Sync,
                    DeliveryType::Async,
                    Command::BroadcastMessageToClient,
                ),
            ] {
                let connect = async {
                    let options = ConsumerOptions::new("g");
                    match kind {
                        DeliveryType::Async => client.consumer(options, NoopListener).await,
                        DeliveryType::Sync => {
                            client
                                .request_consumer(
                                    options,
                                    |request: Message| async move { Ok(request) },
                                )
                                .await
                        }
                    }
                };
                let (consumer, mut socket) = tokio::join!(connect, accept_consumer(&listener));
                let consumer = consumer.unwrap();
                let wrong = Subscription::new("wrong").with_delivery_type(incompatible);
                assert!(matches!(
                    consumer.subscribe(wrong).await,
                    Err(Error::Unsupported(_))
                ));
                let valid = Subscription::new("orders").with_delivery_type(kind);
                let (result, request) = tokio::join!(
                    consumer.subscribe(valid.clone()),
                    confirm_request(
                        &mut socket,
                        Command::SubscribeRequest,
                        Command::SubscribeResponse
                    )
                );
                result.unwrap();
                let PackageBody::Subscription(batch) = request.body else {
                    panic!("expected subscription")
                };
                assert_eq!(batch.topic_list, [valid]);
                let push = message::build_message_package(
                    &EventMeshMessage::new("orders", "unexpected").unwrap(),
                    cmd,
                )
                .unwrap();
                socket.send(push).await.unwrap();
                while let Some(frame) = socket.next().await {
                    assert_eq!(frame.unwrap().header.cmd, Command::ClientGoodbyeRequest);
                }
                let result = consumer.join().await;
                assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn mixed_consumer_routes_by_frame_and_only_replies_to_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
        let client = crate::tcp::TcpClient::new(TcpConfig::new(endpoint)).unwrap();
        let (notified, mut notifications) = tokio::sync::mpsc::unbounded_channel();
        let notify = move |message: Message| {
            notified.send(message).unwrap();
            async { Ok(()) }
        };
        let reply = |request: Message| async {
            assert_eq!(request.into_event_mesh()?.content(), "request");
            let unrelated = message::parse_message(&PackageBody::Text(
                serde_json::json!({
                    "topic": "other", "body": "unrelated",
                    "properties": {"correlation99id":"old-request","cluster":"old-cluster"}
                })
                .to_string(),
            ))?;
            Ok(unrelated.into())
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            let (consumer, mut socket) = tokio::join!(
                client.consumer_with_requests(ConsumerOptions::new("g"), notify, reply),
                accept_consumer(&listener)
            );
            let consumer = consumer.unwrap();
            // A group's first subscription can determine delivery on other
            // sessions. Use the actual command even for the same topic.
            let (subscribed, _) = tokio::join!(
                consumer.subscribe(Subscription::new("orders")),
                confirm_request(
                    &mut socket,
                    Command::SubscribeRequest,
                    Command::SubscribeResponse
                )
            );
            subscribed.unwrap();
            for (cmd, ack) in [
                (
                    Command::AsyncMessageToClient,
                    Command::AsyncMessageToClientAck,
                ),
                (
                    Command::BroadcastMessageToClient,
                    Command::BroadcastMessageToClientAck,
                ),
            ] {
                let push = message::build_message_package(
                    &EventMeshMessage::new("orders", "notification").unwrap(),
                    cmd,
                )
                .unwrap();
                socket.send(push.clone()).await.unwrap();
                let frame = socket.next().await.unwrap().unwrap();
                assert_eq!(frame.header.cmd, ack);
                assert_eq!(frame.header.seq, push.header.seq);
                assert_eq!(
                    notifications
                        .try_recv()
                        .unwrap()
                        .into_event_mesh()
                        .unwrap()
                        .content(),
                    "notification"
                );
            }
            let mut header = Header::new(Command::RequestToClient, "request-seq");
            header.set_property("protocoltype", "eventmeshmessage");
            let request = Package::new(header).with_body(PackageBody::Text(
                serde_json::json!({
                    "topic":"orders", "body":"request", "properties":{"correlation99id":"current"}
                })
                .to_string(),
            ));
            socket.send(request).await.unwrap();
            let response = socket.next().await.unwrap().unwrap();
            assert_eq!(response.header.cmd, Command::ResponseToServer);
            let reply = message::decode_message(&response)
                .unwrap()
                .into_event_mesh()
                .unwrap();
            let context = reply.delivery_context().unwrap();
            assert_eq!(context.attribute("correlation99id"), Some("current"));
            assert_eq!(context.attribute("cluster"), None);
            let ack = socket.next().await.unwrap().unwrap();
            assert_eq!(ack.header.cmd, Command::RequestToClientAck);
            assert_eq!(ack.header.seq.as_deref(), Some("request-seq"));
            assert!(notifications.try_recv().is_err());
            consumer.shutdown();
            consumer.join().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn native_handler_reply_preserves_whitespace_and_sends_ack() {
        native_handler_reply(" \t\n", 4000).await;
    }

    #[tokio::test]
    async fn native_handler_reply_preserves_inherited_ttl_outside_publish_range() {
        native_handler_reply("reply", i64::from(i32::MAX) + 1).await;
    }

    async fn native_handler_reply(content: &'static str, ttl: i64) {
        struct Reply(&'static str);
        impl RequestHandler for Reply {
            async fn handle_request(&self, request: Message) -> Result<Message> {
                let request = request.into_event_mesh()?;
                Ok(EventMeshMessage::new(request.topic(), self.0)?.into())
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (delivered_tx, delivered_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());
            for (request, response) in [
                (Command::HelloRequest, Command::HelloResponse),
                (Command::ListenRequest, Command::ListenResponse),
            ] {
                confirm_request(&mut framed, request, response).await;
            }
            let mut header = Header::new(Command::RequestToClient, "request-seq");
            header.set_property("protocoltype", "eventmeshmessage");
            let request = Package::new(header).with_body(PackageBody::Text(
                serde_json::json!({
                    "topic": "orders", "body": "request",
                    "properties": {"ttl": ttl.to_string(), "correlation99id": "request-id"}
                })
                .to_string(),
            ));
            framed.send(request).await.unwrap();

            let reply = framed
                .next()
                .await
                .expect("handler reply must not close the session")
                .unwrap();
            assert_eq!(reply.header.cmd, Command::ResponseToServer);
            let decoded = message::parse_message(&reply.body).unwrap();
            assert_eq!(decoded.content(), content);
            assert_eq!(decoded.ttl_millis(), Some(ttl));
            assert_eq!(
                decoded
                    .delivery_context()
                    .unwrap()
                    .attribute("correlation99id"),
                Some("request-id")
            );
            let ack = framed
                .next()
                .await
                .expect("handler reply must be followed by ACK")
                .unwrap();
            assert_eq!(ack.header.cmd, Command::RequestToClientAck);
            assert_eq!(ack.header.seq.as_deref(), Some("request-seq"));
            delivered_tx.send(()).unwrap();
            while let Some(frame) = framed.next().await {
                assert_eq!(frame.unwrap().header.cmd, Command::ClientGoodbyeRequest);
            }
        });
        let consumer = TcpConsumer::connect(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_reconnect(ReconnectPolicy::default().with_enabled(false))
                .with_heartbeat_interval(Duration::from_secs(60)),
            &ConsumerOptions::new("reply-test"),
            Handlers::requests(Reply(content)),
        )
        .await
        .unwrap();
        let delivered = tokio::time::timeout(Duration::from_secs(3), delivered_rx).await;
        consumer.shutdown();
        let reason = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .unwrap();
        server.await.unwrap();
        delivered.unwrap().unwrap();
        assert!(matches!(reason, Ok(())));
    }

    #[test]
    fn request_reply_inherits_routing_properties_without_overwriting_reply() {
        let request = EventMeshMessage::builder()
            .topic("request-topic")
            .content("request")
            .ttl_millis(4000)
            .prop("correlationid", "request-id")
            .build()
            .unwrap();
        let reply = EventMeshMessage::builder()
            .topic("reply-topic")
            .content("reply")
            .prop("correlationid", "reply-id")
            .build()
            .unwrap();

        let request = crate::transport::decode_native_message(
            request,
            std::collections::HashMap::from([
                ("cluster".into(), "remote-cluster".into()),
                ("correlationid".into(), "request-id".into()),
                ("ttl".into(), "4000".into()),
            ]),
            crate::transport::metadata::SEQNUM_FIRST,
        )
        .unwrap();
        let mut reply = Message::from(reply);
        inherit_request_metadata(&mut reply, (&Message::from(request)).into()).unwrap();
        let pkg = message::encode_outbound(&reply, Command::ResponseToServer, None)
            .expect("encode reply");
        let encoded = message::parse_message(&pkg.body).expect("decode reply");

        assert_eq!(encoded.ttl_millis(), Some(4000));
        assert_eq!(encoded.get_prop("ttl"), None);
        assert_eq!(encoded.get_prop("cluster"), None);
        assert_eq!(
            encoded.delivery_context().unwrap().attribute("cluster"),
            Some("remote-cluster")
        );
        assert_eq!(encoded.get_prop("correlationid"), Some("reply-id"));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_reply_inherits_request_extensions() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let request = EventBuilderV10::new()
            .id("request")
            .source("urn:test")
            .ty("test")
            .extension("cluster", "remote-cluster")
            .build()
            .expect("build request");
        let reply = EventBuilderV10::new()
            .id("reply")
            .source("urn:test")
            .ty("test")
            .build()
            .expect("build reply");

        let mut reply = Message::from(reply);
        inherit_request_metadata(&mut reply, (&Message::from(request)).into()).unwrap();
        assert_eq!(
            match reply {
                Message::CloudEvent(reply) => reply.extension("cluster").unwrap().to_string(),
                other => panic!("expected CloudEvent, got {other:?}"),
            },
            "remote-cluster"
        );
    }

    #[derive(Clone, Copy)]
    enum MutationFailure {
        Cancel,
        Timeout,
        Rejected,
    }

    #[tokio::test]
    async fn confirmed_topics_progress_during_subscribe_and_replay_without_reordering() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
        let client = crate::tcp::TcpClient::new(
            TcpConfig::new(endpoint).with_reconnect(short_reconnect_policy()),
        )
        .unwrap();
        let (seen, mut deliveries) = tokio::sync::mpsc::unbounded_channel();
        let notify = move |message: Message| {
            seen.send(message.into_event_mesh().unwrap().content().to_string())
                .unwrap();
            async { Ok(()) }
        };
        let push = |topic, content| {
            message::build_message_package(
                &EventMeshMessage::new(topic, content).unwrap(),
                Command::AsyncMessageToClient,
            )
            .unwrap()
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            let (consumer, mut socket) = tokio::join!(
                client.consumer(ConsumerOptions::new("g"), notify),
                accept_consumer(&listener),
            );
            let consumer = consumer.unwrap();
            for replay in [false, true] {
                if replay {
                    drop(socket);
                    socket = accept_consumer(&listener).await;
                }
                let subscribe = async {
                    if !replay {
                        for topic in ["confirmed", "pending"] {
                            consumer.subscribe(Subscription::new(topic)).await.unwrap();
                        }
                    }
                };
                let serve = async {
                    confirm_request(
                        &mut socket,
                        Command::SubscribeRequest,
                        Command::SubscribeResponse,
                    )
                    .await;
                    let pending = socket.next().await.unwrap().unwrap();
                    assert_eq!(pending.header.cmd, Command::SubscribeRequest);
                    let early = push("pending", "early");
                    let active = push("confirmed", "active");
                    let next = push("pending", "next");
                    socket.feed(early.clone()).await.unwrap();
                    socket.send(active.clone()).await.unwrap();
                    let ack = socket.next().await.unwrap().unwrap();
                    assert_eq!(ack.header.cmd, Command::AsyncMessageToClientAck);
                    assert_eq!(ack.header.seq, active.header.seq);
                    assert_eq!(deliveries.try_recv().unwrap(), "active");
                    assert!(deliveries.try_recv().is_err());
                    socket
                        .feed(message::ack(Command::SubscribeResponse, &pending))
                        .await
                        .unwrap();
                    socket.send(next.clone()).await.unwrap();
                    for expected in [early, next] {
                        let ack = socket.next().await.unwrap().unwrap();
                        assert_eq!(ack.header.cmd, Command::AsyncMessageToClientAck);
                        assert_eq!(ack.header.seq, expected.header.seq);
                    }
                    assert_eq!(deliveries.try_recv().unwrap(), "early");
                    assert_eq!(deliveries.try_recv().unwrap(), "next");
                };
                tokio::join!(subscribe, serve);
            }
            consumer.shutdown();
            consumer.join().await.unwrap();
        })
        .await
        .expect("a pending topic cannot hold up confirmed deliveries");
    }

    #[tokio::test]
    async fn cancelled_subscribe_discards_early_push_and_replays_confirmed_topics() {
        uncertain_subscription(
            Command::SubscribeRequest,
            MutationFailure::Cancel,
            short_reconnect_policy(),
        )
        .await;
    }

    #[tokio::test]
    async fn timed_out_unsubscribe_discards_early_push_and_replays_confirmed_topics() {
        uncertain_subscription(
            Command::UnsubscribeRequest,
            MutationFailure::Timeout,
            short_reconnect_policy(),
        )
        .await;
    }

    #[tokio::test]
    async fn rejected_mutations_discard_early_push_and_replay_confirmed_topics() {
        for command in [Command::SubscribeRequest, Command::UnsubscribeRequest] {
            uncertain_subscription(command, MutationFailure::Rejected, short_reconnect_policy())
                .await;
        }
    }

    #[tokio::test]
    async fn uncertain_mutations_stop_the_consumer_when_reconnect_is_disabled() {
        let disabled = ReconnectPolicy::default().with_enabled(false);
        for (command, failure) in [
            (Command::SubscribeRequest, MutationFailure::Timeout),
            (Command::UnsubscribeRequest, MutationFailure::Cancel),
            (Command::UnsubscribeRequest, MutationFailure::Rejected),
        ] {
            uncertain_subscription(command, failure, disabled.clone()).await;
        }
    }

    async fn uncertain_subscription(
        command: Command,
        failure: MutationFailure,
        policy: ReconnectPolicy,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let reconnect = policy.enabled();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut first = Framed::new(stream, TcpCodec::new());
            confirm_request(&mut first, Command::HelloRequest, Command::HelloResponse).await;
            confirm_request(&mut first, Command::ListenRequest, Command::ListenResponse).await;
            confirm_request(
                &mut first,
                Command::SubscribeRequest,
                Command::SubscribeResponse,
            )
            .await;
            let mutation = first.next().await.unwrap().unwrap();
            assert_eq!(mutation.header.cmd, command);
            // The peer can start sending before confirming the mutation.
            let push = |topic, content| {
                message::build_message_package(
                    &EventMeshMessage::new(topic, content).unwrap(),
                    Command::AsyncMessageToClient,
                )
                .unwrap()
            };
            first.send(push("pending", "stale")).await.unwrap();
            if command == Command::SubscribeRequest {
                // A pending topic must not block an unrelated, confirmed one,
                // even if its own early delivery reached the inbox first.
                let active = push("confirmed", "active");
                first.send(active.clone()).await.unwrap();
                let ack = first.next().await.unwrap().unwrap();
                assert_eq!(ack.header.cmd, Command::AsyncMessageToClientAck);
                assert_eq!(ack.header.seq, active.header.seq);
            }
            // The driver can only answer this control frame after it has
            // queued the preceding delivery.
            first
                .send(message::package(Command::ServerGoodbyeRequest))
                .await
                .unwrap();
            let response = first.next().await.unwrap().unwrap();
            assert_eq!(response.header.cmd, Command::ServerGoodbyeResponse);
            if matches!(failure, MutationFailure::Rejected) {
                let response = match command {
                    Command::SubscribeRequest => Command::SubscribeResponse,
                    _ => Command::UnsubscribeResponse,
                };
                let mut rejected = Header::new(response, mutation.header.seq.unwrap());
                rejected.code = 1;
                rejected.desc = Some("partial failure".into());
                first.send(Package::new(rejected)).await.unwrap();
            } else {
                seen_tx.send(()).unwrap();
            }
            assert!(
                !matches!(first.next().await, Some(Ok(_))),
                "unexpected ACK on retired socket"
            );

            if !reconnect {
                return None;
            }
            let (stream, _) = listener.accept().await.unwrap();
            let mut second = Framed::new(stream, TcpCodec::new());
            confirm_request(&mut second, Command::HelloRequest, Command::HelloResponse).await;
            confirm_request(&mut second, Command::ListenRequest, Command::ListenResponse).await;
            let replay = confirm_request(
                &mut second,
                Command::SubscribeRequest,
                Command::SubscribeResponse,
            )
            .await;
            let PackageBody::Subscription(replay) = replay.body else {
                panic!("missing subscription")
            };
            assert_eq!(replay.topic_list, [Subscription::new("confirmed")]);
            let fresh = push("confirmed", "fresh");
            second.send(fresh.clone()).await.unwrap();
            let ack = second.next().await.unwrap().unwrap();
            assert_eq!(ack.header.cmd, Command::AsyncMessageToClientAck);
            assert_eq!(ack.header.seq, fresh.header.seq);
            Some(second)
        });
        let (handled, mut deliveries) = tokio::sync::mpsc::unbounded_channel();
        let consumer = TcpConsumer::connect(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_control_timeout(Duration::from_millis(500))
                .with_reconnect(policy),
            &ConsumerOptions::new("g"),
            Handlers::notifications(move |message: Message| {
                handled
                    .send(message.into_event_mesh().unwrap().content().to_owned())
                    .unwrap();
                async { Ok(()) }
            }),
        )
        .await
        .unwrap();
        consumer
            .subscribe(Subscription::new("confirmed"))
            .await
            .unwrap();
        let mut mutation = Box::pin(async {
            match command {
                Command::SubscribeRequest => consumer.subscribe(Subscription::new("pending")).await,
                _ => consumer.unsubscribe_all().await,
            }
        });
        match failure {
            MutationFailure::Rejected => {
                assert!(
                    matches!(mutation.await, Err(Error::Server { code: 1, message }) if message == "partial failure")
                );
                // A repeated subscription must not succeed from the old cache.
                assert!(matches!(
                    consumer.subscribe(Subscription::new("confirmed")).await,
                    Err(Error::ChannelClosed(_))
                ));
            }
            MutationFailure::Cancel => {
                tokio::select! {
                    result = &mut mutation => panic!("mutation finished before peer read it: {result:?}"),
                    seen = seen_rx => seen.unwrap(),
                }
                drop(mutation);
            }
            MutationFailure::Timeout => assert!(matches!(mutation.await, Err(Error::Timeout(_)))),
        }
        let _socket = tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
        if command == Command::SubscribeRequest {
            assert_eq!(deliveries.try_recv().unwrap(), "active");
        }
        if reconnect {
            assert_eq!(deliveries.try_recv().unwrap(), "fresh");
            consumer.shutdown();
            consumer.join().await.unwrap();
        } else {
            let result = tokio::time::timeout(Duration::from_secs(3), consumer.join())
                .await
                .unwrap();
            assert!(matches!(result, Err(Error::ChannelClosed(_))));
        }
        assert!(deliveries.try_recv().is_err());
    }

    /// Session-wide unsubscribe removes all confirmed subscriptions locally.
    #[tokio::test]
    async fn unsubscribe_clears_all_local_state() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());

            // 1. HELLO handshake.
            let hello = framed.next().await.unwrap().unwrap();
            assert_eq!(hello.header.cmd, Command::HelloRequest);
            let hello_resp = Package::new(Header::new(Command::HelloResponse, "hello-seq"));
            framed.send(hello_resp).await.unwrap();

            // 2. Reply to LISTEN_REQUEST.
            let req = framed.next().await.unwrap().unwrap();
            assert_eq!(req.header.cmd, Command::ListenRequest);
            framed
                .send(Package::new(Header::new(
                    Command::ListenResponse,
                    req.header.seq.clone().unwrap_or_default(),
                )))
                .await
                .unwrap();

            // 3. Reply to each SUBSCRIBE_REQUEST with SubscribeResponse (code 0).
            for _ in 0..2 {
                let req = framed.next().await.unwrap().unwrap();
                assert_eq!(req.header.cmd, Command::SubscribeRequest);
                let resp = Package::new(Header::new(
                    Command::SubscribeResponse,
                    req.header.seq.clone().unwrap_or_default(),
                ));
                framed.send(resp).await.unwrap();
            }

            // 4. Reply to the UNSUBSCRIBE_REQUEST with UnsubscribeResponse (code 0).
            let req = framed.next().await.unwrap().unwrap();
            assert_eq!(req.header.cmd, Command::UnsubscribeRequest);
            let resp = Package::new(Header::new(
                Command::UnsubscribeResponse,
                req.header.seq.clone().unwrap_or_default(),
            ));
            framed.send(resp).await.unwrap();

            // Keep the connection alive until the client drops it.
            let _ = SinkExt::<Package>::close(&mut framed).await;
        });

        let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
            .with_control_timeout(Duration::from_secs(3))
            .with_heartbeat_interval(Duration::from_secs(60));

        let consumer = TcpConsumer::connect(
            config,
            &ConsumerOptions::new("g"),
            Handlers::both(NoopListener, |request: Message| async move { Ok(request) }),
        )
        .await
        .expect("connect");

        // Subscribe to two topics. Each call records into `self.subscriptions`.
        let item_a = Subscription::new("A").with_delivery_type(DeliveryType::Sync);
        let item_b = Subscription::new("B");
        consumer
            .subscribe(item_a.clone())
            .await
            .expect("subscribe A");
        consumer
            .subscribe(item_a)
            .await
            .expect("idempotent subscribe");
        consumer.subscribe(item_b).await.expect("subscribe B");
        for invalid in [
            Subscription::new("A"),
            Subscription::new("B").with_delivery_mode(DeliveryMode::Broadcast),
            Subscription::new("C")
                .with_delivery_type(DeliveryType::Sync)
                .with_delivery_mode(DeliveryMode::Broadcast),
        ] {
            assert!(matches!(
                consumer.subscribe(invalid).await,
                Err(Error::Unsupported(_))
            ));
        }
        {
            let subs = consumer.subscriptions.lock().await;
            assert_eq!(subs.len(), 2, "both subscriptions should be recorded");
        }

        // The public operation removes every topic in this session.
        consumer.unsubscribe_all().await.expect("unsubscribe all");
        {
            let subs = consumer.subscriptions.lock().await;
            assert!(
                subs.is_empty(),
                "local subscriptions must be fully cleared after unsubscribe, got: {:?}",
                *subs
            );
        }

        consumer.shutdown();
        let _ = consumer.join().await;
        let _ = server.await;
    }

    /// When the server returns a non-zero code for UNSUBSCRIBE_REQUEST, the
    /// SDK must return `Err(Server)` — not `Ok` with a failed response.
    /// Local subscription state must be preserved on failure.
    #[tokio::test]
    async fn unsubscribe_nonzero_returns_err() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());

            // 1. HELLO handshake.
            let hello = framed.next().await.unwrap().unwrap();
            assert_eq!(hello.header.cmd, Command::HelloRequest);
            framed
                .send(Package::new(Header::new(
                    Command::HelloResponse,
                    "hello-seq",
                )))
                .await
                .unwrap();

            // 2. Reply to LISTEN_REQUEST.
            let req = framed.next().await.unwrap().unwrap();
            assert_eq!(req.header.cmd, Command::ListenRequest);
            framed
                .send(Package::new(Header::new(
                    Command::ListenResponse,
                    req.header.seq.clone().unwrap_or_default(),
                )))
                .await
                .unwrap();

            // 3. Reply to SUBSCRIBE_REQUEST with code 0.
            let req = framed.next().await.unwrap().unwrap();
            assert_eq!(req.header.cmd, Command::SubscribeRequest);
            framed
                .send(Package::new(Header::new(
                    Command::SubscribeResponse,
                    req.header.seq.clone().unwrap_or_default(),
                )))
                .await
                .unwrap();

            // 4. Reply to UNSUBSCRIBE_REQUEST with code 1 (FAIL).
            let req = framed.next().await.unwrap().unwrap();
            assert_eq!(req.header.cmd, Command::UnsubscribeRequest);
            let mut resp = Header::new(
                Command::UnsubscribeResponse,
                req.header.seq.clone().unwrap_or_default(),
            );
            resp.code = 1;
            resp.desc = Some("group not found".into());
            framed.send(Package::new(resp)).await.unwrap();

            let _ = SinkExt::<Package>::close(&mut framed).await;
        });

        let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
            .with_control_timeout(Duration::from_secs(3))
            .with_heartbeat_interval(Duration::from_secs(60));

        let consumer = TcpConsumer::connect(
            config,
            &ConsumerOptions::new("g"),
            Handlers::requests(|request: Message| async move { Ok(request) }),
        )
        .await
        .expect("connect");

        let item = Subscription::new("A").with_delivery_type(DeliveryType::Sync);
        consumer.subscribe(item).await.expect("subscribe");

        // Server returns code 1 → must be Err, not Ok.
        let err = consumer.unsubscribe_all().await.expect_err("should fail");
        assert!(
            err.to_string().contains("server error"),
            "expected Server error, got: {err}"
        );

        // Local state must be preserved on failure.
        let subs = consumer.subscriptions.lock().await;
        assert_eq!(
            subs.len(),
            1,
            "subscriptions must not be cleared on failure"
        );

        consumer.shutdown();
        let _ = consumer.join().await;
        let _ = server.await;
    }

    #[tokio::test]
    async fn shutdown_preserves_replay_rejection_while_an_active_handler_finishes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
        let client = crate::tcp::TcpClient::new(
            TcpConfig::new(endpoint).with_reconnect(short_reconnect_policy()),
        )
        .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let notify = {
            let started = started.clone();
            let release = release.clone();
            move |_: Message| {
                started.notify_one();
                let release = release.clone();
                async move {
                    release.notified().await;
                    Ok(())
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            let (consumer, mut first) = tokio::join!(
                client.consumer(ConsumerOptions::new("g"), notify),
                accept_consumer(&listener),
            );
            let consumer = consumer.unwrap();
            for topic in ["active", "pending"] {
                let (result, _) = tokio::join!(
                    consumer.subscribe(Subscription::new(topic)),
                    confirm_request(
                        &mut first,
                        Command::SubscribeRequest,
                        Command::SubscribeResponse
                    ),
                );
                result.unwrap();
            }
            drop(first);

            let mut second = accept_consumer(&listener).await;
            confirm_request(
                &mut second,
                Command::SubscribeRequest,
                Command::SubscribeResponse,
            )
            .await;
            let pending = second.next().await.unwrap().unwrap();
            assert_eq!(pending.header.cmd, Command::SubscribeRequest);
            let push = message::build_message_package(
                &EventMeshMessage::new("active", "payload").unwrap(),
                Command::AsyncMessageToClient,
            )
            .unwrap();
            second.send(push).await.unwrap();
            started.notified().await;
            let mut rejection = message::ack(Command::SubscribeResponse, &pending);
            rejection.header.code = 17;
            second.send(rejection).await.unwrap();
            // The replay owns this lock until it has observed the rejection.
            drop(consumer.subscriptions.lock().await);
            consumer.shutdown();
            release.notify_one();

            let ack = second.next().await.unwrap().unwrap();
            assert_eq!(ack.header.cmd, Command::AsyncMessageToClientAck);
            let err = consumer.join().await.unwrap_err();
            let Error::TcpReplay { operation, source } = err else {
                panic!("expected replay failure, got {err:?}");
            };
            assert_eq!(
                operation,
                TcpReplayOperation::Subscribe {
                    topic: "pending".into()
                }
            );
            assert!(matches!(*source, Error::Server { code: 17, .. }));
        })
        .await
        .expect("shutdown must finish after the handler is released");
    }

    #[tokio::test]
    async fn rejected_reconnect_replay_stops_the_consumer() {
        for (rejected, expected_operation) in [
            (
                Command::SubscribeRequest,
                TcpReplayOperation::Subscribe {
                    topic: "orders".into(),
                },
            ),
            (Command::ListenRequest, TcpReplayOperation::Listen),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut first = Framed::new(stream, TcpCodec::new());
                for (request, response) in [
                    (Command::HelloRequest, Command::HelloResponse),
                    (Command::ListenRequest, Command::ListenResponse),
                    (Command::SubscribeRequest, Command::SubscribeResponse),
                ] {
                    confirm_request(&mut first, request, response).await;
                }
                drop(first);

                let (stream, _) = listener.accept().await.unwrap();
                let mut second = Framed::new(stream, TcpCodec::new());
                confirm_request(&mut second, Command::HelloRequest, Command::HelloResponse).await;
                let response = if rejected == Command::ListenRequest {
                    Command::ListenResponse
                } else {
                    confirm_request(&mut second, Command::ListenRequest, Command::ListenResponse)
                        .await;
                    Command::SubscribeResponse
                };
                let replay = second.next().await.unwrap().unwrap();
                assert_eq!(replay.header.cmd, rejected);
                let mut rejection = Header::new(response, replay.header.seq.unwrap());
                rejection.code = 17;
                rejection.desc = Some("replay rejected".into());
                second.send(Package::new(rejection)).await.unwrap();
                let _ = tokio::time::timeout(Duration::from_secs(3), second.next()).await;
            });

            let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_control_timeout(Duration::from_secs(3))
                .with_reconnect(short_reconnect_policy());
            let consumer = TcpConsumer::connect(
                config,
                &ConsumerOptions::new("g"),
                Handlers::notifications(NoopListener),
            )
            .await
            .unwrap();
            consumer
                .subscribe(Subscription::new("orders"))
                .await
                .unwrap();
            let error = tokio::time::timeout(Duration::from_secs(5), consumer.join())
                .await
                .expect("rejected replay must stop the consumer")
                .unwrap_err();
            assert!(std::error::Error::source(&error).is_some());
            let Error::TcpReplay { operation, source } = error else {
                panic!("expected replay failure, got {error:?}");
            };
            assert_eq!(operation, expected_operation);
            assert!(matches!(
                *source, Error::Server { code: 17, message } if message == "replay rejected"
            ));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn session_control_bypasses_a_busy_consumer_and_survives_cancelled_join() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handler = {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            move |_: Message| {
                started.notify_one();
                let release = Arc::clone(&release);
                async move {
                    release.notified().await;
                    Ok(())
                }
            }
        };
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = Framed::new(stream, TcpCodec::new());
            confirm_request(&mut socket, Command::HelloRequest, Command::HelloResponse).await;
            confirm_request(&mut socket, Command::ListenRequest, Command::ListenResponse).await;
            socket
                .send(
                    message::build_message_package(
                        &EventMeshMessage::new("orders", "in flight").unwrap(),
                        Command::AsyncMessageToClient,
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            started.notified().await;
            let mut goodbye = message::package(Command::ServerGoodbyeRequest);
            goodbye.header.seq = None;
            socket.send(goodbye).await.unwrap();
            let response = socket.next().await.unwrap().unwrap();
            assert_eq!(response.header.cmd, Command::ServerGoodbyeResponse);
            assert_eq!(response.header.seq, None);

            socket
                .send(message::package(Command::RedirectToClient).with_body(
                    PackageBody::RedirectInfo(RedirectInfo {
                        ip: "10.0.0.11".into(),
                        port: 10000,
                    }),
                ))
                .await
                .unwrap();
            assert!(
                socket.next().await.is_none(),
                "the redirect must close this session without a business ACK"
            );
        });
        let consumer = TcpConsumer::connect(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap()),
            &ConsumerOptions::new("g"),
            Handlers::notifications(handler),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("control frames must not wait for the handler")
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), consumer.join())
                .await
                .is_err()
        );
        release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(2), consumer.join())
            .await
            .unwrap();
        assert!(matches!(result, Err(Error::TcpRedirect { ip, port: 10000 }) if ip == "10.0.0.11"));
    }

    /// The server sends `REDIRECT_TO_CLIENT` with an `ip`/`port` body.
    /// The receive loop must stop promptly and `join` must report the
    /// advertised redirect address.
    #[tokio::test]
    async fn redirect_to_client_returns_redirect_reason() {
        assert_redirect(ReconnectPolicy::default()).await;
    }

    #[tokio::test]
    async fn redirect_survives_immediate_eof_without_reconnect() {
        assert_redirect(ReconnectPolicy::default().with_enabled(false)).await;
    }

    async fn assert_redirect(reconnect: ReconnectPolicy) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());

            confirm_request(&mut framed, Command::HelloRequest, Command::HelloResponse).await;
            confirm_request(&mut framed, Command::ListenRequest, Command::ListenResponse).await;
            let redirect = Package::new(Header::new(Command::RedirectToClient, "redirect-seq"))
                .with_body(PackageBody::RedirectInfo(RedirectInfo {
                    ip: "10.0.0.9".into(),
                    port: 10000,
                }));
            framed.send(redirect).await.unwrap();

            let _ = SinkExt::<Package>::close(&mut framed).await;
        });

        let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
            .with_reconnect(reconnect)
            .with_control_timeout(Duration::from_secs(3))
            .with_heartbeat_interval(Duration::from_secs(60));

        let consumer = TcpConsumer::connect(
            config,
            &ConsumerOptions::new("g"),
            Handlers::notifications(NoopListener),
        )
        .await
        .expect("connect");

        // The redirect frame should make the driver exit on its own.
        // join must return promptly with the redirect reason.
        let reason = tokio::time::timeout(Duration::from_secs(10), consumer.join()).await;
        assert!(
            reason.is_ok(),
            "REDIRECT_TO_CLIENT should stop the receive loop promptly"
        );

        assert!(
            matches!(reason.unwrap(), Err(Error::TcpRedirect { ip, port: 10000 }) if ip == "10.0.0.9")
        );

        server.await.unwrap();
    }
}
