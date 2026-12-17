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

//! Read, write, heartbeat, and push routing for one connected socket.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};
use tokio_util::codec::{Encoder, Framed};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::config::TcpConfig;
use crate::error::Error;

use super::super::codec::TcpCodec;
use super::super::frame::{Command, Package};
use super::super::message;
use super::dispatcher::{OutboundCommand, PendingKey, RpcDispatcher};
use super::supervisor::{ConnectionState, SocketPhase};
use super::InboundPackage;

#[derive(Debug)]
pub(super) enum IoExitReason {
    Cancelled,
    AllSendersDropped,
    IoError(Error),
    ServerClosed,
    SlowConsumer,
    HeartbeatFailed(Error),
    Terminal(Error),
}

impl IoExitReason {
    /// A queued frame is already encoded. Its sender can observe a write
    /// timeout or socket error as well as join(), which keeps the original.
    fn flush_error(&self) -> Error {
        match self {
            Self::IoError(Error::Timeout(timeout)) => Error::Timeout(*timeout),
            Self::IoError(Error::Io(error)) => Error::Io(match error.raw_os_error() {
                Some(code) => std::io::Error::from_raw_os_error(code),
                None => std::io::Error::new(error.kind(), error.to_string()),
            }),
            Self::IoError(error) => Error::Tcp(error.to_string()),
            _ => Error::ChannelClosed("TCP socket write cancelled".into()),
        }
    }
}

/// The supervisor retains these channels across socket generations.
pub(super) struct DriverChannels {
    pub(super) outbound_rx: mpsc::Receiver<OutboundCommand>,
    pub(super) pending_cancel_rx: mpsc::UnboundedReceiver<PendingKey>,
    pub(super) inbound_tx: mpsc::Sender<InboundPackage>,
}

/// Owns one socket and borrows the connection's queues and pending requests
/// until that socket exits. A driver cannot be reused after reconnect.
pub(super) struct SocketDriver<'a> {
    pub(super) framed: Framed<TcpStream, TcpCodec>,
    pub(super) generation: u64,
    pub(super) cancel: CancellationToken,
    pub(super) shutdown: &'a CancellationToken,
    pub(super) stop_reconnect: &'a CancellationToken,
    pub(super) state: &'a Mutex<ConnectionState>,
    pub(super) config: &'a TcpConfig,
    pub(super) channels: &'a mut DriverChannels,
    pub(super) dispatcher: &'a mut RpcDispatcher,
    pub(super) is_producer: bool,
}

impl SocketDriver<'_> {
    pub(super) async fn run(mut self) -> IoExitReason {
        use tokio::time::MissedTickBehavior;

        let mut heartbeat = tokio::time::interval(self.config.heartbeat_interval());
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        heartbeat.tick().await;
        // Keep at most one outstanding probe on this socket. A short tick
        // interval must not replace the sequence or extend its deadline.
        let mut heartbeat_seq = None;
        let timeout = self.config.control_timeout();
        let heartbeat_expiry = tokio::time::sleep(timeout);
        tokio::pin!(heartbeat_expiry);
        let mut missed_heartbeat = false;

        // Check cancellation before each turn, but poll the ready queues,
        // socket and heartbeat fairly even under sustained outbound traffic.
        while !self.cancel.is_cancelled() {
            tokio::select! {
                _ = self.cancel.cancelled() => break,

                key = self.channels.pending_cancel_rx.recv() => {
                    if let Some(key) = key {
                        self.dispatcher.cancel(&key);
                    }
                }

                command = self.channels.outbound_rx.recv() => {
                    match command {
                        Some(OutboundCommand::SendAndFlush { frame, completion_tx }) => {
                            // Skip queued writes cancelled before reaching the socket.
                            if completion_tx.is_closed() {
                                continue;
                            }
                            match self.write_frame(frame).await {
                                Ok(()) => {
                                    let _ = completion_tx.send(Ok(()));
                                }
                                Err(reason) => {
                                    let _ = completion_tx.send(Err(reason.flush_error()));
                                    return reason;
                                }
                            }
                        }
                        Some(OutboundCommand::Request { frame, key, response_tx }) => {
                            if !self.dispatcher.register(key, response_tx) {
                                continue;
                            }
                            if let Err(reason) = self.write_frame(frame).await {
                                // Let the supervisor retire the generation before
                                // it wakes pending RPCs, including a replay.
                                return reason;
                            }
                        }
                        None => {
                            debug!("all senders dropped, stopping connection task");
                            return IoExitReason::AllSendersDropped;
                        }
                    }
                }

                result = self.framed.next() => {
                    match result {
                        Some(Ok(package)) if package.header.cmd == Command::HeartbeatResponse => {
                            if heartbeat_seq.is_none() || package.header.seq != heartbeat_seq {
                                debug!("ignoring unmatched TCP heartbeat response");
                                continue;
                            }
                            if let Err(error) = message::response_from_pkg(&package)
                                .ensure_success("heartbeat rejected")
                            {
                                warn!(%error, "TCP heartbeat rejected");
                                return IoExitReason::HeartbeatFailed(error);
                            }
                            heartbeat_seq = None;
                            missed_heartbeat = false;
                        }
                        Some(Ok(package)) => {
                            if let Some(reason) = self.handle_inbound(package).await {
                                return reason;
                            }
                        }
                        Some(Err(error)) => {
                            warn!(%error, "read error, connection lost");
                            return IoExitReason::IoError(error);
                        }
                        None => {
                            info!("connection closed by server");
                            return IoExitReason::ServerClosed;
                        }
                    }
                }

                _ = heartbeat.tick(), if heartbeat_seq.is_none() => {
                    let probe = message::heartbeat();
                    heartbeat_seq = probe.header.seq.clone();
                    if let Err(reason) = self.write_frame(probe).await {
                        return reason;
                    }
                    match super::deadline_after(timeout) {
                        Ok(deadline) => heartbeat_expiry.as_mut().reset(deadline),
                        Err(error) => return IoExitReason::HeartbeatFailed(error),
                    }
                    debug!("heartbeat sent");
                }

                _ = &mut heartbeat_expiry, if heartbeat_seq.is_some() => {
                    warn!(?timeout, "TCP heartbeat timed out");
                    if missed_heartbeat {
                        return IoExitReason::HeartbeatFailed(Error::Timeout(timeout));
                    }
                    missed_heartbeat = true;
                    heartbeat_seq = None;
                }
            }
        }
        // Only send GOODBYE for a whole-connection shutdown on an idle socket.
        // An interrupted write returns early so a partially written business
        // frame can never be flushed as a side effect of sending GOODBYE.
        if self.shutdown.is_cancelled() {
            let budget = timeout.min(Duration::from_millis(100));
            let _ = tokio::time::timeout(budget, self.framed.send(message::goodbye())).await;
        }
        debug!("socket driver cancelled");
        IoExitReason::Cancelled
    }

    async fn handle_inbound(&mut self, package: Package) -> Option<IoExitReason> {
        // Session control must not wait behind a business handler. In
        // particular, EOF may immediately follow a redirect.
        match package.header.cmd {
            Command::RedirectToClient => {
                return Some(match message::redirect_error(package.body) {
                    Some(error) => IoExitReason::Terminal(error),
                    None => {
                        warn!("invalid TCP redirect");
                        IoExitReason::IoError(Error::Tcp("invalid TCP redirect".into()))
                    }
                });
            }
            Command::ServerGoodbyeRequest => {
                let response = message::echo_response(Command::ServerGoodbyeResponse, package);
                return self.write_frame(response).await.err();
            }
            _ => {}
        }

        let seq = package.header.seq.clone().unwrap_or_default();
        if let Some(response_tx) =
            self.dispatcher
                .take_response(self.generation, package.header.cmd, seq)
        {
            if package.header.code == 0
                && matches!(
                    package.header.cmd,
                    Command::ListenResponse | Command::SubscribeResponse
                )
            {
                // Commit readiness before an immediately following EOF. Replay
                // and user changes are serialized, so only replay responses
                // can arrive while a subscription count is outstanding.
                let mut state = self.state.lock().await;
                match (&mut state.phase, package.header.cmd) {
                    (SocketPhase::Connected, Command::ListenResponse)
                    | (SocketPhase::Replaying(1), Command::SubscribeResponse) => {
                        state.phase = SocketPhase::Ready;
                    }
                    (SocketPhase::Replaying(left), Command::SubscribeResponse) => *left -= 1,
                    _ => {}
                }
            }
            if package.header.cmd == Command::ResponseToClient {
                // Push handlers queue their ACKs. Only this driver drains the
                // queue, so awaiting a queued ACK here would deadlock.
                let ack =
                    message::delivery_ack(Command::ResponseToClientAck, package.header.seq.clone());
                if let Err(reason) = self.write_frame(ack).await {
                    // Retire the socket, but keep the reply we already received.
                    let _ = response_tx.send(Ok(package));
                    return Some(reason);
                }
            }
            let _ = response_tx.send(Ok(package));
            return None;
        }

        // Only forward business pushes for this role. A producer without a
        // handler closes its receiver as soon as it takes the connection.
        match package.header.cmd {
            Command::AsyncMessageToClient
            | Command::BroadcastMessageToClient
            | Command::RequestToClient
                if !self.is_producer => {}
            // A late rejection can be header-only. It is an RPC status,
            // never a business push or a reason to reconnect the session.
            Command::ResponseToClient if self.is_producer && package.header.code == 0 => {}
            cmd => {
                debug!(?cmd, "dropping unmatched TCP response");
                return None;
            }
        }

        let position = if self.is_producer {
            0
        } else {
            let mut state = self.state.lock().await;
            // The consumer stops draining the inbox at shutdown. Let its
            // active handler flush the reply and ACK on this socket.
            if self.stop_reconnect.is_cancelled() {
                return None;
            }
            state.deliveries.received += 1;
            state.deliveries.received
        };
        match self.channels.inbound_tx.try_send(InboundPackage {
            generation: self.generation,
            position,
            package,
        }) {
            Ok(()) => None,
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!(
                    "inbound channel full — disconnecting to trigger server redelivery of \
                     unacked messages"
                );
                Some(IoExitReason::SlowConsumer)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                debug!("inbound channel closed (no push reader)");
                None
            }
        }
    }

    async fn write_frame<T>(&mut self, frame: T) -> Result<(), IoExitReason>
    where
        TcpCodec: Encoder<T, Error = Error>,
    {
        let timeout = self.config.control_timeout();
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(IoExitReason::Cancelled),
            result = tokio::time::timeout(timeout, self.framed.send(frame)) => match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => {
                    warn!(%error, "TCP write failed; connection lost");
                    Err(IoExitReason::IoError(error))
                }
                Err(_) => {
                    warn!(?timeout, "TCP write timed out; connection lost");
                    Err(IoExitReason::IoError(Error::Timeout(timeout)))
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    use super::*;
    use crate::config::Endpoint;
    use crate::transport::tcp::frame::{Header, PackageBody};

    #[tokio::test]
    async fn failed_ack_retires_the_socket_but_preserves_the_matched_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut socket = TcpStream::connect(addr).await.unwrap();
        let _peer = listener.accept().await.unwrap();
        // Fail the ACK locally without racing a remote disconnect.
        socket.shutdown().await.unwrap();

        let mut dispatcher = RpcDispatcher::new();
        let (tx, mut rx) = oneshot::channel();
        let cmd = Command::ResponseToClient;
        assert!(dispatcher.register(Arc::new((1, cmd, "request".into())), tx));
        let cancel = CancellationToken::new();
        let mut driver = SocketDriver {
            framed: Framed::new(socket, TcpCodec::new()),
            generation: 1,
            cancel: cancel.clone(),
            shutdown: &CancellationToken::new(),
            stop_reconnect: &CancellationToken::new(),
            state: &Mutex::new(ConnectionState {
                generation: 1,
                phase: SocketPhase::Ready,
                socket_cancel: cancel,
                publish_gate: None,
                delivery_failure: None,
                deliveries: Default::default(),
            }),
            config: &TcpConfig::new(Endpoint::new("127.0.0.1", addr.port()).unwrap()),
            channels: &mut DriverChannels {
                outbound_rx: mpsc::channel(1).1,
                pending_cancel_rx: mpsc::unbounded_channel().1,
                inbound_tx: mpsc::channel(1).0,
            },
            dispatcher: &mut dispatcher,
            is_producer: true,
        };
        let reply = Package {
            header: Header::new(cmd, "request"),
            body: PackageBody::Text("pong".into()),
        };
        let exit = driver.handle_inbound(reply).await;
        assert!(matches!(exit, Some(IoExitReason::IoError(Error::Io(_)))));
        let received = rx.try_recv().unwrap().unwrap();
        assert!(matches!(received.body, PackageBody::Text(body) if body == "pong"));
    }
}
