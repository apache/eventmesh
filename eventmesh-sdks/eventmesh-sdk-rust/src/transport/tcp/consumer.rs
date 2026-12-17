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
use std::sync::Arc;

use tokio::sync::{watch, Mutex};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::combine_cleanup_results;
use crate::config::TcpConfig;
use crate::error::{Error, Result, TcpReplayOperation};
use crate::handler::{check_handler, Handlers};
use crate::subscription::{DeliveryMode, DeliveryType, Subscription};
use crate::transport::task::BackgroundTask;
use crate::transport::tcp::connection::{
    DeliveryFailure, InboundPackage, InboundQueue, TcpConnection, CHANNEL_CAPACITY,
};
use crate::transport::tcp::delivery::dispatch;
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
/// after three seconds, even when the message has a longer `ttl`. This includes
/// time queued behind other handlers. Before stopping, use
/// [`Self::unsubscribe_all`] and [`Self::drain`] to finish local deliveries.
///
/// The incoming command selects the handler. A missing handler stops the
/// consumer without an ACK or reconnect. Only `REQUEST_TO_CLIENT` sends a business reply.
/// Native replies require nonempty content. Whitespace is preserved.
/// The SDK restores the current request's route and uses its business
/// sequence, unique ID and TTL as defaults. Business properties come
/// from the handler's reply.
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
        group: impl Into<String>,
        handlers: Handlers<impl NotificationHandler, impl RequestHandler>,
    ) -> Result<Self> {
        let group = group.into();
        crate::config::validate_group("consumer", &group)?;
        let user_agent = UserAgent::from_role(&config, group, "sub")?;
        let (conn, inbound_rx, reconnect_rx) = TcpConnection::connect(config, user_agent).await?;

        let shutdown = conn.stop_reconnect_token();
        let subscriptions = Arc::new(Mutex::new(Vec::new()));
        let pending = watch::Sender::new(Pending::None);

        if let Err(error) = conn.control(message::listen()).await {
            if matches!(error, Error::ChannelClosed(_)) {
                // A redirect retires the socket and drops the pending LISTEN.
                // There is no consumer handle yet to report it through join().
                // Cancel any reconnect before waiting for the terminal reason.
                conn.shutdown();
                conn.wait_for_shutdown().await?;
            }
            return Err(error);
        }
        debug!("LISTEN ok, entering receive loop");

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
    /// On a ready session with no subscriptions this succeeds locally.
    /// The Java Runtime ignores the unsubscribe body and clears the entire
    /// session. Failed requests keep local subscriptions available for replay.
    /// A push received before the response may start its handler after this
    /// method returns. Use [`Self::drain`] before switching application state.
    /// Rejection, timeout or cancellation of a queued request closes that
    /// session and applies the configured reconnect policy.
    /// A call during reconnect can return [`Error::ChannelClosed`] before replay starts.
    pub async fn unsubscribe_all(&self) -> Result<()> {
        let mut subscriptions = self.subscriptions.lock().await;
        self.ensure_running()?;
        if subscriptions.is_empty() {
            return self.conn.ready_generation().await.map(|_| ());
        }
        let _change = PendingChange::start(&self.pending, Pending::All);
        self.conn.control(message::unsubscribe()).await?;
        subscriptions.clear();
        Ok(())
    }

    /// Wait for deliveries already accepted on the current socket, including
    /// deferred pushes and the active handler. Success includes local writes
    /// of replies and ACKs. It does not confirm receipt by Runtime.
    ///
    /// The snapshot fixes which deliveries must finish and leaves subscriptions
    /// open. A later push on a confirmed topic can run ahead of a delivery
    /// awaiting subscription confirmation. Handlers run serially, so that
    /// later handler can delay the drain.
    ///
    /// To stop, call [`Self::unsubscribe_all`], then `drain().await`, [`Self::shutdown`]
    /// and [`Self::join`]. Runtime can still send a late push after the snapshot.
    /// An unready socket, shutdown or disconnection before completion returns
    /// [`Error::ChannelClosed`]. A new call after recovery covers only the
    /// replacement socket.
    ///
    /// Cancelling the wait leaves processing running. No handler deadline is
    /// imposed. Do not await a drain inside this consumer's own handler.
    pub async fn drain(&self) -> Result<()> {
        self.conn.drain().await
    }

    fn ensure_running(&self) -> Result<()> {
        if self.shutdown.is_cancelled() {
            return Err(Error::ChannelClosed("TCP consumer is shut down".into()));
        }
        Ok(())
    }

    /// Stop reconnecting and signal the receive-loop driver to stop.
    ///
    /// Queued deliveries and new pushes are discarded without an ACK.
    /// Call [`Self::drain`] first to finish queued work.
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
    /// If an established socket fails with no retries left, this returns the original
    /// I/O, frame decoding or write timeout error under the same precedence rule.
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
    ///
    /// Only the first completed `join()` receives the terminal result. Other
    /// concurrent or later calls return `Ok(())` even if the consumer failed.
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
            last_received: 0,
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
                    let generation = delivery.generation;
                    if let Err(error) = dispatch(delivery, &conn, &handlers, ack).await {
                        if let DeliveryFailure::Permanent(error) = error {
                            if conn.is_generation_active(generation).await || shutdown.is_cancelled() {
                                break Err(error);
                            }
                            continue;
                        }
                        if shutdown.is_cancelled() {
                            break Err(error.into_error());
                        }
                        warn!(%error, "failed TCP delivery, closing its session without ACK");
                        match conn.request_reconnect(generation, error).await {
                            Ok(next) => recovering_generation = Some(next),
                            Err(error) => break Err(error),
                        }
                    } else {
                        conn.mark_flushed(generation, inbox.flushed_through()).await;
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
        conn.shutdown();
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
    last_received: u64,
}

impl ConsumerInbox {
    // A confirmed topic can bypass an earlier deferred push. After dispatch
    // completes, the oldest remaining deferral bounds the contiguous prefix.
    fn flushed_through(&self) -> u64 {
        self.deferred
            .front()
            .map_or(self.last_received, |(_, push)| push.position - 1)
    }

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
            self.last_received = delivery.position;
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
mod tests;
