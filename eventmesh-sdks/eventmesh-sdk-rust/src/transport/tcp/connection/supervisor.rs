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

//! Connection establishment, HELLO handshake, and reconnect supervision.

use std::sync::atomic::AtomicBool;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex};
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::config::TcpConfig;
use crate::error::{Error, Result};

use super::super::codec::TcpCodec;
use super::super::frame::{Command, UserAgent};
use super::super::message;
use super::dispatcher::RpcDispatcher;
use super::driver::{DriverChannels, IoExitReason, SocketDriver};
use super::{deadline_after, DeliveryFailure, InboundQueue};

/// LISTEN precedes subscription replay. A socket is ready for user changes
/// and a fresh retry budget only after the last replay response.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SocketPhase {
    Disconnected,
    Connected,
    Replaying(usize),
    Ready,
}

#[derive(Debug)]
pub(super) struct ConnectionState {
    pub(super) generation: u64,
    pub(super) phase: SocketPhase,
    pub(super) socket_cancel: CancellationToken,
    /// Belongs to this generation only. A recovered delivery failure must
    /// never replace the reason a later session terminates.
    pub(super) delivery_failure: Option<DeliveryFailure>,
}

impl ConnectionState {
    /// A cancelled RPC can invalidate its socket synchronously, before the
    /// supervisor gets a chance to advance the generation.
    pub(super) fn is_active(&self) -> bool {
        self.phase != SocketPhase::Disconnected && !self.socket_cancel.is_cancelled()
    }
}

/// Owns the connection's configuration, channels and shared lifecycle state
/// across all socket generations.
pub(super) struct ConnectionSupervisor {
    pub(super) config: TcpConfig,
    pub(super) user_agent: UserAgent,
    pub(super) channels: DriverChannels,
    pub(super) inbound_rx: Weak<InboundQueue>,
    pub(super) reconnect_tx: watch::Sender<u64>,
    pub(super) state: Arc<Mutex<ConnectionState>>,
    pub(super) deliver_orphan_responses: Arc<AtomicBool>,
    pub(super) cancel: CancellationToken,
    #[cfg(test)]
    pub(super) alive: Arc<AtomicBool>,
}

impl ConnectionSupervisor {
    pub(super) async fn establish(&self) -> Result<Framed<TcpStream, TcpCodec>> {
        let peer = self.config.endpoint().authority();
        let connect_timeout = self.config.connect_timeout();
        let control_timeout = self.config.control_timeout();
        debug!(%peer, "connecting TCP");
        let stream = tokio::time::timeout(connect_timeout, TcpStream::connect(&peer))
            .await
            .map_err(|_| Error::Timeout(connect_timeout))??;
        stream.set_nodelay(true).ok();

        let mut framed = Framed::new(stream, TcpCodec::new());
        debug!("sending HELLO");
        let deadline = deadline_after(control_timeout)?;
        tokio::time::timeout_at(deadline, framed.send(message::hello(&self.user_agent)))
            .await
            .map_err(|_| Error::Timeout(control_timeout))??;

        match tokio::time::timeout_at(deadline, framed.next()).await {
            Err(_) => Err(Error::Timeout(control_timeout)),
            Ok(None) => Err(Error::Tcp("connection closed during HELLO".into())),
            Ok(Some(Err(error))) => Err(error),
            Ok(Some(Ok(response))) if response.header.cmd == Command::RedirectToClient => {
                Err(message::redirect_error(response.body)
                    .unwrap_or_else(|| Error::Tcp("invalid TCP redirect during HELLO".into())))
            }
            Ok(Some(Ok(response))) if response.header.cmd == Command::HelloResponse => {
                if response.header.code != 0 {
                    return Err(Error::Server {
                        code: response.header.code,
                        message: response
                            .header
                            .desc
                            .unwrap_or_else(|| "HELLO rejected".into()),
                    });
                }
                debug!(code = response.header.code, "HELLO ok");
                Ok(framed)
            }
            Ok(Some(Ok(response))) => Err(Error::Tcp(format!(
                "unexpected response to HELLO: {:?}",
                response.header.cmd
            ))),
        }
    }

    pub(super) async fn run(mut self, mut framed: Framed<TcpStream, TcpCodec>) -> Result<()> {
        let mut dispatcher = RpcDispatcher::new();
        let reconnect = self.config.reconnect();
        let mut attempt = 0;
        let mut backoff = reconnect.initial_backoff();
        let mut failure = None;
        loop {
            let (generation, socket_cancel) = {
                let state = self.state.lock().await;
                (state.generation, state.socket_cancel.clone())
            };
            // Consuming the driver releases the old socket before backoff
            // or another HELLO, allowing unacknowledged deliveries to recover.
            let reason = SocketDriver {
                framed,
                generation,
                cancel: socket_cancel,
                shutdown: &self.cancel,
                state: &self.state,
                config: &self.config,
                channels: &mut self.channels,
                dispatcher: &mut dispatcher,
                deliver_orphan_responses: &self.deliver_orphan_responses,
            }
            .run()
            .await;

            let delivery_failure = {
                let mut state = self.state.lock().await;
                // HELLO restores a producer immediately. A consumer can lose
                // any number of sockets between HELLO and the final replay ACK.
                // All of them belong to the same recovery until then.
                if self.user_agent.purpose == "pub" || state.phase == SocketPhase::Ready {
                    attempt = 0;
                    backoff = reconnect.initial_backoff();
                    failure = None;
                }
                state.phase = SocketPhase::Disconnected;
                state.generation = state.generation.wrapping_add(1);
                #[cfg(test)]
                self.alive.store(false, Ordering::Release);
                dispatcher.connection_lost();
                while self.channels.outbound_rx.try_recv().is_ok() {}
                state.delivery_failure.take()
            };
            // The sole sender is idle between socket drivers. Release the
            // entire bounded queue before any replacement can push to it.
            if let Some(inbound) = self.inbound_rx.upgrade() {
                inbound.discard_pending();
            }

            let heartbeat_failure = match reason {
                IoExitReason::Terminal(error) => return Err(error),
                IoExitReason::Cancelled if !self.cancel.is_cancelled() => {
                    debug!("socket closed for consumer recovery");
                    None
                }
                IoExitReason::Cancelled | IoExitReason::AllSendersDropped => {
                    debug!(?reason, "connection task exiting");
                    return Ok(());
                }
                IoExitReason::HeartbeatFailed(error) => Some(error),
                IoExitReason::IoError | IoExitReason::ServerClosed | IoExitReason::SlowConsumer => {
                    None
                }
            };

            if self.cancel.is_cancelled() {
                return Ok(());
            }
            failure = failure.or(match delivery_failure {
                Some(DeliveryFailure::Decode(error))
                | Some(DeliveryFailure::Processing(error @ Error::Handler(_))) => Some(error),
                Some(DeliveryFailure::Processing(error)) if !reconnect.enabled() => {
                    Some(Error::ChannelClosed(format!(
                        "TCP session ended with reconnect disabled: {error}"
                    )))
                }
                _ => heartbeat_failure,
            });
            if !reconnect.enabled() {
                return Err(failure.unwrap_or_else(|| {
                    Error::ChannelClosed("TCP session ended with reconnect disabled".into())
                }));
            }

            // No new handshake is possible when retries are set to zero or
            // the last socket was lost before replay could finish.
            if attempt >= reconnect.max_retries() {
                warn!(attempts = attempt, "TCP reconnect attempts exhausted");
                return Err(failure
                    .unwrap_or_else(|| Error::Tcp("TCP reconnect attempts exhausted".into())));
            }

            loop {
                attempt += 1;
                debug!(attempt, ?backoff, "reconnect backoff");
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {
                        debug!("cancelled during reconnect backoff");
                        return Ok(());
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = backoff.saturating_mul(2).min(reconnect.max_backoff());

                let result = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => {
                        debug!("cancelled during reconnect attempt");
                        return Ok(());
                    }
                    result = self.establish() => result,
                };

                match result {
                    Ok(new_framed) => {
                        info!(attempt, peer = %self.config.endpoint().authority(), "TCP reconnected");
                        let generation = {
                            let mut state = self.state.lock().await;
                            state.socket_cancel = self.cancel.child_token();
                            state.phase = SocketPhase::Connected;
                            state.generation
                        };
                        #[cfg(test)]
                        self.alive.store(true, Ordering::Release);
                        // Retain the newest generation even if the consumer
                        // is still handling a delivery from an older socket.
                        self.reconnect_tx.send_replace(generation);
                        framed = new_framed;
                        break;
                    }
                    Err(error @ Error::TcpRedirect { .. }) => return Err(error),
                    Err(error) => {
                        warn!(attempt, %error, "reconnect attempt failed");
                        if attempt == reconnect.max_retries() {
                            return Err(failure.unwrap_or_else(|| Error::TcpReconnect {
                                attempts: attempt,
                                source: Box::new(error),
                            }));
                        }
                    }
                }
            }
        }
    }
}
