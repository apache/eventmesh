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

//! TCP connection engine — the core of the transport.
//!
//! Corresponds to the Java SDK's `TcpClient` abstract base: manages the TCP
//! socket, the read/write loop, heartbeat, and request-response correlation
//! via a driver-owned map keyed by socket generation, response command and `seq`.
//!
//! ## Reconnect
//!
//! When automatic reconnect is enabled (the default), the background
//! task automatically re-establishes the TCP connection + HELLO handshake after
//! an I/O error or server-side close. Consumers receive a watch channel at
//! connection setup to replay subscriptions after HELLO. A successful HELLO
//! resets the producer's retry budget and backoff. Consumers require LISTEN
//! and every replayed subscription to succeed before their budget and backoff reset.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::combine_cleanup_results;
use crate::config::TcpConfig;
use crate::error::{Error, Result};
use crate::transport::task::BackgroundTask;

use super::codec::EncodedFrame;
use super::frame::{Command, Package, UserAgent};
use super::message;

mod dispatcher;
mod driver;
mod supervisor;

use dispatcher::{OutboundCommand, PendingCancellation, PendingKey};
use driver::DriverChannels;
use supervisor::{ConnectionState, ConnectionSupervisor, SocketPhase};

/// Default channel capacity for outbound and inbound message queues.
pub(super) const CHANNEL_CAPACITY: usize = 256;

fn deadline_after(timeout: Duration) -> Result<tokio::time::Instant> {
    tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| Error::InvalidArgument("TCP timeout is too large".into()))
}

/// A server push with the identity of the socket that received it.
pub(crate) struct InboundPackage {
    pub(crate) generation: u64,
    /// Receive order within the consumer's socket. Producer pushes use zero.
    pub(super) position: u64,
    pub(crate) package: Package,
}

/// The role is the only waiter. The supervisor can discard queued deliveries
/// between sockets even while that role is suspended in a handler or replay.
pub(super) struct InboundQueue(std::sync::Mutex<mpsc::Receiver<InboundPackage>>);

impl InboundQueue {
    fn channel(capacity: usize) -> (mpsc::Sender<InboundPackage>, Arc<Self>) {
        let (tx, rx) = mpsc::channel(capacity);
        (tx, Arc::new(Self(std::sync::Mutex::new(rx))))
    }

    pub(super) async fn recv(&self) -> Option<InboundPackage> {
        // Lock only for the poll. Holding a guard while waiting for a message
        // would block teardown of an idle socket.
        std::future::poll_fn(|cx| self.0.lock().expect("TCP inbox poisoned").poll_recv(cx)).await
    }

    fn discard_pending(&self) {
        let mut queue = self.0.lock().expect("TCP inbox poisoned");
        while queue.try_recv().is_ok() {}
    }
}

/// Classify by where an error occurred. A codec error returned by a handler
/// follows handler recovery, but a reply that cannot be encoded is terminal.
#[derive(Debug, thiserror::Error)]
pub(super) enum DeliveryFailure {
    #[error(transparent)]
    Permanent(Error),
    #[error(transparent)]
    Decode(Error),
    #[error(transparent)]
    Processing(#[from] Error),
}

impl DeliveryFailure {
    fn without_reconnect(self) -> Error {
        match self {
            Self::Processing(error @ Error::Handler(_)) => error,
            Self::Processing(error) => Error::ChannelClosed(format!(
                "TCP session ended with reconnect disabled: {error}"
            )),
            other => other.into_error(),
        }
    }

    pub(super) fn into_error(self) -> Error {
        match self {
            Self::Permanent(error) | Self::Decode(error) | Self::Processing(error) => error,
        }
    }
}

/// A connected TCP transport.
///
/// Created by [`TcpConnection::connect`], which performs the TCP connect +
/// HELLO handshake. A background task handles all I/O (read, write, heartbeat)
/// and, when reconnecting is enabled, automatically re-establishes the
/// connection after failures.
///
/// Call [`TcpConnection::io`] for request-response (blocks until the matching
/// reply arrives, keyed by the header `seq`), or [`TcpConnection::send_and_flush`]
/// for writes without a server acknowledgement.
pub struct TcpConnection {
    /// Outbound: write packages into the background task's send loop.
    outbound_tx: mpsc::Sender<OutboundCommand>,
    /// Non-blocking cancellation path to the driver-owned pending map.
    pending_cancel_tx: mpsc::UnboundedSender<PendingKey>,
    /// Serializes enqueue commitment with connection teardown.
    state: Arc<Mutex<ConnectionState>>,
    /// Only an explicit shutdown cancels a producer's submitted operations.
    shutdown: CancellationToken,
    /// Background tasks can stop I/O without invalidating delivered results.
    cancel: CancellationToken,
    /// A consumer can stop recovery while draining a delivery on its socket.
    stop_reconnect: CancellationToken,
    reconnect_enabled: bool,
    /// Shared budget for control RPCs and socket writes. Business requests
    /// use their own per-call deadline.
    control_timeout: Duration,
    max_event_size: Option<usize>,
    /// Background task handle.
    join: Mutex<BackgroundTask<Result<()>>>,
}

impl TcpConnection {
    /// Connect to the server, perform the HELLO handshake, and start the
    /// background I/O + heartbeat task.
    ///
    /// `connect_timeout` bounds the socket connection and `control_timeout`
    /// bounds the HELLO response, mirroring Java's separate 1-second Netty
    /// connect timeout and 20-second protocol request timeout.
    ///
    /// The `reconnect` config controls automatic reconnection after I/O errors.
    /// When enabled, the background task re-establishes the connection with
    /// exponential backoff after failures.
    ///
    /// The caller owns the role's receivers from the start. A producer only
    /// keeps the inbox if it has a handler, and never needs replay events.
    pub(super) async fn connect(
        config: TcpConfig,
        user_agent: UserAgent,
    ) -> Result<(Arc<Self>, Arc<InboundQueue>, watch::Receiver<u64>)> {
        let control_timeout = config.control_timeout();
        let max_event_size = config.max_event_size();
        let reconnect_enabled = config.reconnect().max_retries() != 0;
        let (outbound_tx, outbound_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (pending_cancel_tx, pending_cancel_rx) = mpsc::unbounded_channel();
        let (inbound_tx, inbound_rx) = InboundQueue::channel(CHANNEL_CAPACITY);
        let (reconnect_tx, reconnect_rx) = watch::channel(0);
        let shutdown = CancellationToken::new();
        let cancel = shutdown.child_token();
        let stop_reconnect = cancel.child_token();
        let state = Arc::new(Mutex::new(ConnectionState {
            generation: 0,
            phase: SocketPhase::Connected,
            socket_cancel: cancel.child_token(),
            publish_gate: ConnectionState::new_publish_gate(&config),
            delivery_failure: None,
            deliveries: Default::default(),
        }));
        let supervisor = ConnectionSupervisor {
            config,
            user_agent,
            channels: DriverChannels {
                outbound_rx,
                pending_cancel_rx,
                inbound_tx,
            },
            inbound_rx: Arc::downgrade(&inbound_rx),
            reconnect_tx,
            state: Arc::clone(&state),
            cancel: cancel.clone(),
            stop_reconnect: stop_reconnect.clone(),
        };

        // Return initial connection and HELLO failures to the caller. The
        // supervisor owns all later attempts once the first socket is ready.
        let framed = supervisor.establish().await?;
        info!(peer = %supervisor.config.endpoint().authority(), "TCP connected");
        let join = tokio::spawn(supervisor.run(framed));

        let conn = Arc::new(Self {
            outbound_tx,
            pending_cancel_tx,
            state,
            shutdown,
            cancel,
            stop_reconnect,
            reconnect_enabled,
            control_timeout,
            max_event_size,
            join: Mutex::new(BackgroundTask::new(join)),
        });
        Ok((conn, inbound_rx, reconnect_rx))
    }

    pub(super) fn max_event_size(&self) -> Option<usize> {
        self.max_event_size
    }

    /// Cancelling this token stops backoff and HELLO without interrupting a
    /// reply or ACK on the current socket. Full shutdown cancels both.
    pub(super) fn stop_reconnect_token(&self) -> CancellationToken {
        self.stop_reconnect.clone()
    }

    /// Send a request and await a matching response command and sequence on
    /// the same socket within `timeout`.
    ///
    /// Corresponds to Java `TcpClient.io()`.
    pub async fn io(&self, pkg: Package, timeout: Duration) -> Result<Package> {
        self.io_at_generation(pkg, timeout, None).await
    }

    /// A control operation completes only after a successful server response.
    pub(super) async fn control(&self, pkg: Package) -> Result<()> {
        self.io_at_generation(pkg, self.control_timeout, None)
            .await
            .map(|_| ())
    }

    /// LISTEN makes this socket eligible for pushes. It only completes
    /// recovery by itself if no subscriptions need to be restored.
    pub(super) async fn replay_listen(&self, generation: u64, count: usize) -> Result<()> {
        {
            let mut state = self.state.lock().await;
            if !state.is_active() || state.generation != generation {
                return Err(Self::inactive_error());
            }
            if count != 0 {
                state.phase = SocketPhase::Replaying(count);
            }
        }
        self.replay_control(message::listen(), generation).await
    }

    /// Subscription replay is valid only on the socket that requested it.
    pub(super) async fn replay_control(&self, pkg: Package, generation: u64) -> Result<()> {
        self.io_at_generation(pkg, self.control_timeout, Some(generation))
            .await
            .map(|_| ())
    }

    async fn io_at_generation(
        &self,
        pkg: Package,
        timeout: Duration,
        expected: Option<u64>,
    ) -> Result<Package> {
        let deadline = deadline_after(timeout)?;
        let response_cmd = match pkg.header.cmd {
            Command::AsyncMessageToServer => Command::AsyncMessageToServerAck,
            Command::RequestToServer => Command::ResponseToClient,
            Command::ListenRequest => Command::ListenResponse,
            Command::SubscribeRequest => Command::SubscribeResponse,
            Command::UnsubscribeRequest => Command::UnsubscribeResponse,
            cmd => {
                return Err(Error::InvalidArgument(format!(
                    "unexpected TCP RPC: {cmd:?}"
                )))
            }
        };
        let seq =
            pkg.header.seq.clone().ok_or_else(|| {
                Error::InvalidArgument("TCP RPC requires a request sequence".into())
            })?;
        let frame = EncodedFrame::new(pkg)?;
        let (tx, rx) = oneshot::channel();

        // Reserve capacity first, then commit the pending registration and
        // enqueue while holding the lifecycle lock. Teardown takes this same
        // lock before invalidating the generation and draining the queue, so a
        // sender that slept on a full channel cannot enqueue onto the next
        // socket after teardown has completed.
        let user_mutation = expected.is_none()
            && matches!(
                response_cmd,
                Command::SubscribeResponse | Command::UnsubscribeResponse
            );
        // Snapshot the permit queue and its generation under the same lock.
        let (generation, publish_gate) = match response_cmd {
            Command::AsyncMessageToServerAck => {
                let state = self.state.lock().await;
                if !state.is_active() {
                    return Err(Self::inactive_error());
                }
                (state.generation, state.publish_gate.clone())
            }
            _ if user_mutation => (self.ready_generation().await?, None),
            _ => (self.active_generation().await?, None),
        };
        if expected.is_some_and(|expected| expected != generation) {
            return Err(Self::inactive_error());
        }
        let _publish_guard = match publish_gate {
            Some(gate) => Some(tokio::select! {
                biased;
                _ = self.cancelled() => return Err(Self::inactive_error()),
                _ = tokio::time::sleep_until(deadline) => return Err(Error::Timeout(timeout)),
                permit = gate.acquire_owned() => permit.map_err(|_| Self::inactive_error())?,
            }),
            None => None,
        };
        let permit = self.reserve_outbound(deadline, timeout).await?;
        let pending_key = Arc::new((generation, response_cmd, seq));
        let uncertain_subscription = {
            let state = self.state.lock().await;
            if !state.is_active() || state.generation != generation {
                return Err(Self::inactive_error());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Timeout(timeout));
            }
            permit.send(OutboundCommand::Request {
                frame,
                key: pending_key.clone(),
                response_tx: tx,
            });
            // Once a mutation is queued the peer may apply it before we see
            // the ACK, even when a later step fails on the server. An error
            // or dropped future retires only this socket.
            // The supervisor will replay the last confirmed subscriptions.
            user_mutation.then(|| state.socket_cancel.clone().drop_guard())
        };

        let mut pending_cancellation =
            PendingCancellation::new(pending_key, self.pending_cancel_tx.clone());

        // Wait for the response using the same deadline that bounded queue
        // reservation, so backpressure consumes the caller's timeout budget
        // instead of starting a fresh timer after enqueue.
        // Once submitted, the dispatcher owns the result. On disconnect it
        // drops unresolved senders and leaves completed replies available.
        let cancel = match response_cmd {
            Command::AsyncMessageToServerAck | Command::ResponseToClient => &self.shutdown,
            _ => &self.cancel,
        };
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Self::inactive_error()),
            _ = tokio::time::sleep_until(deadline) => Err(Error::Timeout(timeout)),
            response = rx => match response {
                Ok(response) => response,
                Err(_) => Err(Error::ChannelClosed(
                    "connection task exited while waiting for response".into(),
                )),
            },
        }?;
        // The driver removes the entry before delivering the response.
        pending_cancellation.disarm();
        let failure = match response_cmd {
            Command::ListenResponse => "listen failed",
            Command::SubscribeResponse => "subscribe failed",
            Command::UnsubscribeResponse => "unsubscribe failed",
            _ => return Ok(response),
        };
        message::response_from_pkg(&response).ensure_success(failure)?;
        if let Some(guard) = uncertain_subscription {
            guard.disarm();
        }
        Ok(response)
    }

    async fn reserve_outbound(
        &self,
        deadline: tokio::time::Instant,
        timeout: Duration,
    ) -> Result<mpsc::Permit<'_, OutboundCommand>> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(Self::inactive_error()),
            _ = tokio::time::sleep_until(deadline) => Err(Error::Timeout(timeout)),
            permit = self.outbound_tx.reserve() => permit.map_err(|_| {
                Error::ChannelClosed("connection send loop exited".into())
            }),
        }
    }

    /// Flush the optional reply before its ACK on the original socket. Both
    /// writes and any queue waits share one control timeout.
    pub(super) async fn finish_delivery(
        &self,
        generation: u64,
        reply: Option<EncodedFrame>,
        ack: EncodedFrame,
    ) -> Result<()> {
        let deadline = deadline_after(self.control_timeout)?;
        if let Some(reply) = reply {
            self.send_and_flush_until(reply, Some(generation), deadline)
                .await?;
        }
        self.send_and_flush_until(ack, Some(generation), deadline)
            .await
    }

    pub(super) async fn is_generation_active(&self, generation: u64) -> bool {
        let state = self.state.lock().await;
        state.is_active() && state.generation == generation
    }

    /// Snapshot the current socket without holding any locks across the wait.
    pub(super) async fn drain(&self) -> Result<()> {
        let (target, mut flushed) = {
            let state = self.state.lock().await;
            if state.phase != SocketPhase::Ready || !state.is_active() {
                return Err(Self::inactive_error());
            }
            (
                state.deliveries.received,
                state.deliveries.flushed.subscribe(),
            )
        };
        tokio::select! {
            biased;
            _ = self.stop_reconnect.cancelled() => Err(Self::inactive_error()),
            result = flushed.wait_for(|position| *position >= target) => {
                result.map(|_| ()).map_err(|_| Error::ChannelClosed(
                    "TCP socket closed before deliveries drained".into(),
                ))
            }
        }
    }

    pub(super) async fn mark_flushed(&self, generation: u64, through: u64) {
        let mut state = self.state.lock().await;
        if state.generation == generation && state.is_active() {
            // Completed pushes may have bypassed a deferred topic. Only
            // advancing the contiguous prefix can satisfy a waiting drain.
            state.deliveries.completed += 1;
            state.deliveries.flushed.send_if_modified(|last| {
                if through <= *last {
                    return false;
                }
                *last = through;
                true
            });
        }
    }

    /// Wait for the package to be flushed to the local socket, without
    /// waiting for a server ACK. Queueing and write completion share one
    /// timeout budget. A timeout during a write leaves delivery uncertain.
    pub async fn send_and_flush(&self, pkg: Package) -> Result<()> {
        let deadline = deadline_after(self.control_timeout)?;
        self.send_and_flush_until(EncodedFrame::new(pkg)?, None, deadline)
            .await
    }

    async fn send_and_flush_until(
        &self,
        frame: EncodedFrame,
        generation: Option<u64>,
        deadline: tokio::time::Instant,
    ) -> Result<()> {
        let timeout = self.control_timeout;
        let (completion_tx, completion_rx) = oneshot::channel();
        self.enqueue_send(
            OutboundCommand::SendAndFlush {
                frame,
                completion_tx,
            },
            deadline,
            timeout,
            generation,
        )
        .await?;

        // A broadcast can have finished flushing before the connection ends.
        let cancel = if generation.is_none() {
            &self.shutdown
        } else {
            &self.cancel
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Self::inactive_error()),
            _ = tokio::time::sleep_until(deadline) => Err(Error::Timeout(timeout)),
            result = completion_rx => result.map_err(|_| Error::ChannelClosed(
                "connection task exited before completing the socket write".into(),
            ))?,
        }
    }

    async fn enqueue_send(
        &self,
        command: OutboundCommand,
        deadline: tokio::time::Instant,
        timeout: Duration,
        expected: Option<u64>,
    ) -> Result<()> {
        let generation = self.active_generation().await?;
        if expected.is_some_and(|expected| expected != generation) {
            return Err(Self::inactive_error());
        }
        let permit = self.reserve_outbound(deadline, timeout).await?;
        let state = self.state.lock().await;
        if !state.is_active() || state.generation != generation {
            return Err(Self::inactive_error());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::Timeout(timeout));
        }
        permit.send(command);
        Ok(())
    }

    pub(super) async fn active_generation(&self) -> Result<u64> {
        let state = self.state.lock().await;
        if state.is_active() {
            Ok(state.generation)
        } else {
            Err(Self::inactive_error())
        }
    }

    /// A caller can hold the subscription lock or be the old handler that
    /// must finish before replay starts. Never wait for replay here.
    pub(super) async fn ready_generation(&self) -> Result<u64> {
        let state = self.state.lock().await;
        if state.phase == SocketPhase::Ready && state.is_active() {
            Ok(state.generation)
        } else {
            Err(Error::ChannelClosed("TCP session is not ready".into()))
        }
    }

    fn inactive_error() -> Error {
        Error::ChannelClosed("connection is not active (reconnecting or shut down)".into())
    }

    /// Retire the socket without a GOODBYE and return the earliest generation
    /// that can recover. The supervisor reports failures for the active socket.
    pub(super) async fn request_reconnect(
        &self,
        expected_generation: u64,
        error: DeliveryFailure,
    ) -> Result<u64> {
        let mut state = self.state.lock().await;
        if state.generation != expected_generation || state.phase == SocketPhase::Disconnected {
            // Shutdown can retire the only socket between handler completion
            // and this lock. The role must then report the error itself.
            if !self.reconnect_enabled {
                return Err(error.without_reconnect());
            }
            return Ok(state.generation);
        }
        // Cancellation invalidates the socket immediately. Leave its last
        // confirmed phase for the supervisor to account for retry attempts.
        state.delivery_failure = Some(error);
        state.socket_cancel.cancel();
        Ok(state.generation.wrapping_add(1))
    }

    /// Wake queued publishers and interrupt push handlers on a terminal exit.
    /// The supervisor keeps the outbound receiver across reconnects and drops
    /// it on every terminal exit, including those without explicit shutdown.
    pub(super) async fn cancelled(&self) {
        tokio::select! {
            _ = self.cancel.cancelled() => {}
            _ = self.outbound_tx.closed() => {}
        }
    }

    /// Stop the supervisor and producer pushes without waiting for their tasks.
    /// The driver can flush a best-effort CLIENT_GOODBYE on an idle socket.
    pub(super) fn shutdown(&self) {
        self.shutdown.cancel();
    }

    // Internal cleanup must leave the parent token untouched.
    pub(super) fn stop_io(&self) {
        self.cancel.cancel();
    }

    /// Wait for a role's receive loop, including a possible in-flight reply.
    /// Even a panicked loop must release the socket. Preserve both task
    /// results until the final await so cancellation cannot lose a failure.
    pub(super) async fn join_driver(&self, driver: &mut BackgroundTask<Result<()>>) -> Result<()> {
        driver.wait().await;
        self.stop_io();
        let connection_result = self.wait_for_shutdown().await;
        let driver_result = driver
            .take_result()
            .unwrap_or(Ok(Ok(())))
            .unwrap_or_else(|error| Err(Error::Tcp(format!("TCP receive task failed: {error}"))));
        combine_cleanup_results(driver_result, connection_result)
    }

    /// Wait for connection completion and retain errors across cancelled waits.
    pub(crate) async fn wait_for_shutdown(&self) -> Result<()> {
        let mut task = self.join.lock().await;
        task.wait().await;
        task.take_result()
            .unwrap_or(Ok(Ok(())))
            .map_err(|error| Error::Tcp(format!("TCP connection task failed: {error}")))?
    }
}

impl Drop for TcpConnection {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests;
