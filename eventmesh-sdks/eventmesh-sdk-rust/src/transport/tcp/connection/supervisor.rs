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

use std::sync::{Arc, Weak};

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex, Semaphore};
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
    /// Only this socket's publishers share the permit. The previous holder
    /// can still be suspended with a matched ACK after a reconnect.
    pub(super) publish_gate: Option<Arc<Semaphore>>,
    /// Belongs to this generation only. A recovered delivery failure must
    /// never replace the reason a later session terminates.
    pub(super) delivery_failure: Option<DeliveryFailure>,
    pub(super) deliveries: DeliveryProgress,
}

/// Consumer pushes on one socket, numbered from one in receive order.
/// The sender stays in the connection state. Replacing it wakes old drains.
#[derive(Debug)]
pub(super) struct DeliveryProgress {
    pub(super) received: u64,
    pub(super) completed: u64,
    pub(super) flushed: watch::Sender<u64>,
}

impl Default for DeliveryProgress {
    fn default() -> Self {
        Self {
            received: 0,
            completed: 0,
            flushed: watch::Sender::new(0),
        }
    }
}

impl ConnectionState {
    pub(super) fn new_publish_gate(config: &TcpConfig) -> Option<Arc<Semaphore>> {
        config
            .serialized_publish()
            .then(|| Arc::new(Semaphore::new(1)))
    }

    pub(super) fn retire_socket(&mut self) {
        self.phase = SocketPhase::Disconnected;
        self.generation = self.generation.wrapping_add(1);
        if let Some(gate) = self.publish_gate.take() {
            gate.close();
        }
    }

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
    pub(super) cancel: CancellationToken,
    pub(super) stop_reconnect: CancellationToken,
}

#[derive(Debug)]
enum ExitDecision {
    Stop(Result<()>),
    Reconnect(Option<Error>),
}

/// A shutdown can race with cancellation of a failed socket. Preserve a
/// terminal failure already recorded on that socket, but allow the caller to
/// stop an incomplete recovery without reporting its provisional error.
fn on_socket_exit(
    reason: IoExitReason,
    delivery: Option<DeliveryFailure>,
    previous_failure: Option<Error>,
    attempt: usize,
    max_retries: usize,
    stopping: bool,
) -> ExitDecision {
    let (heartbeat, socket_error) = match reason {
        IoExitReason::Terminal(error) => return ExitDecision::Stop(Err(error)),
        IoExitReason::AllSendersDropped => return ExitDecision::Stop(Ok(())),
        // Only an interrupted socket is a clean stop. EOF or I/O failure on
        // the last replay socket has already exhausted the recovery budget.
        IoExitReason::Cancelled if stopping && delivery.is_none() => {
            return ExitDecision::Stop(Ok(()));
        }
        IoExitReason::HeartbeatFailed(error) => (Some(error), None),
        IoExitReason::IoError(error) => (None, Some(error)),
        IoExitReason::Cancelled | IoExitReason::ServerClosed | IoExitReason::SlowConsumer => {
            (None, None)
        }
    };
    let failure = match delivery {
        Some(error) if max_retries == 0 => {
            return ExitDecision::Stop(Err(error.without_reconnect()))
        }
        Some(DeliveryFailure::Permanent(error)) => return ExitDecision::Stop(Err(error)),
        Some(DeliveryFailure::Decode(error))
        | Some(DeliveryFailure::Processing(error @ Error::Handler(_))) => Some(error),
        _ => heartbeat,
    };
    let failure = previous_failure.or(failure);
    if attempt < max_retries {
        return if stopping {
            ExitDecision::Stop(Ok(()))
        } else {
            ExitDecision::Reconnect(failure)
        };
    }
    // Only the last socket's I/O error matters. Retaining an earlier one
    // across retries would mask the final connect or HELLO failure.
    let error = failure.or(socket_error).unwrap_or_else(|| {
        if max_retries == 0 {
            Error::ChannelClosed("TCP session ended with reconnect disabled".into())
        } else {
            Error::Tcp("TCP reconnect attempts exhausted".into())
        }
    });
    ExitDecision::Stop(Err(error))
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
        let is_producer = self.user_agent.purpose == "pub";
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
                stop_reconnect: &self.stop_reconnect,
                state: &self.state,
                config: &self.config,
                channels: &mut self.channels,
                dispatcher: &mut dispatcher,
                is_producer,
            }
            .run()
            .await;

            let delivery_failure = {
                let mut state = self.state.lock().await;
                // HELLO restores a producer immediately. A consumer can lose
                // any number of sockets between HELLO and the final replay ACK.
                // All of them belong to the same recovery until then.
                if is_producer || state.phase == SocketPhase::Ready {
                    attempt = 0;
                    backoff = reconnect.initial_backoff();
                    failure = None;
                }
                state.retire_socket();
                let progress = std::mem::take(&mut state.deliveries);
                let unfinished = progress.received - progress.completed;
                if unfinished != 0 {
                    warn!(
                        generation,
                        unfinished, "TCP socket closed with unfinished deliveries"
                    );
                }
                dispatcher.connection_lost();
                while self.channels.outbound_rx.try_recv().is_ok() {}
                state.delivery_failure.take()
            };
            // The sole sender is idle between socket drivers. Release the
            // entire bounded queue before any replacement can push to it.
            if let Some(inbound) = self.inbound_rx.upgrade() {
                inbound.discard_pending();
            }

            failure = match on_socket_exit(
                reason,
                delivery_failure,
                failure,
                attempt,
                reconnect.max_retries(),
                self.stop_reconnect.is_cancelled(),
            ) {
                ExitDecision::Stop(result) => return result,
                ExitDecision::Reconnect(failure) => failure,
            };

            loop {
                attempt += 1;
                debug!(attempt, ?backoff, "reconnect backoff");
                tokio::select! {
                    biased;
                    _ = self.stop_reconnect.cancelled() => {
                        debug!("cancelled during reconnect backoff");
                        return Ok(());
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = backoff.saturating_mul(2).min(reconnect.max_backoff());

                let result = tokio::select! {
                    biased;
                    _ = self.stop_reconnect.cancelled() => {
                        debug!("cancelled during reconnect attempt");
                        return Ok(());
                    }
                    result = self.establish() => result,
                };

                match result {
                    Ok(new_framed) => {
                        let generation = {
                            let mut state = self.state.lock().await;
                            if self.stop_reconnect.is_cancelled() {
                                return Ok(());
                            }
                            state.socket_cancel = self.cancel.child_token();
                            state.publish_gate = ConnectionState::new_publish_gate(&self.config);
                            state.phase = SocketPhase::Connected;
                            state.generation
                        };
                        info!(attempt, peer = %self.config.endpoint().authority(), "TCP reconnected");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_terminal_write_timeout_reaches_join() {
        let timeout = std::time::Duration::from_secs(2);
        let exit = |attempt, retries| {
            on_socket_exit(
                IoExitReason::IoError(Error::Timeout(timeout)),
                None,
                None,
                attempt,
                retries,
                false,
            )
        };
        assert!(matches!(exit(0, 1), ExitDecision::Reconnect(None)));
        for retries in [0, 1] {
            assert!(matches!(
                exit(retries, retries),
                ExitDecision::Stop(Err(Error::Timeout(duration))) if duration == timeout
            ));
        }
    }

    #[test]
    fn shutdown_distinguishes_terminal_delivery_failures_from_interrupted_recovery() {
        let failed = || {
            Some(DeliveryFailure::Processing(Error::handler(
                "handler failed",
            )))
        };
        let exit = |delivery, retries| {
            on_socket_exit(IoExitReason::Cancelled, delivery, None, 0, retries, true)
        };
        assert!(matches!(exit(None, 0), ExitDecision::Stop(Ok(()))));
        assert!(matches!(exit(failed(), 1), ExitDecision::Stop(Ok(()))));
        assert!(matches!(
            exit(failed(), 0),
            ExitDecision::Stop(Err(Error::Handler(_)))
        ));
    }

    #[test]
    fn shutdown_only_interrupts_recovery_while_the_last_socket_is_alive() {
        let stop =
            |reason| on_socket_exit(reason, None, Some(Error::handler("original")), 1, 1, true);
        assert!(matches!(
            stop(IoExitReason::Cancelled),
            ExitDecision::Stop(Ok(()))
        ));
        for reason in [
            IoExitReason::ServerClosed,
            IoExitReason::IoError(Error::Io(std::io::Error::other("connection lost"))),
            IoExitReason::SlowConsumer,
        ] {
            assert!(matches!(
                stop(reason),
                ExitDecision::Stop(Err(Error::Handler(_)))
            ));
        }
    }

    #[test]
    fn recovery_keeps_the_first_failure_until_the_last_socket_is_lost() {
        let decode = DeliveryFailure::Decode(Error::InvalidMessage("malformed push".into()));
        let ExitDecision::Reconnect(failure) =
            on_socket_exit(IoExitReason::Cancelled, Some(decode), None, 0, 1, false)
        else {
            panic!("the first failure must allow one retry");
        };
        let heartbeat =
            IoExitReason::HeartbeatFailed(Error::Timeout(std::time::Duration::from_secs(1)));
        assert!(matches!(
            on_socket_exit(heartbeat, None, failure, 1, 1, false),
            ExitDecision::Stop(Err(Error::InvalidMessage(_)))
        ));
    }
}
