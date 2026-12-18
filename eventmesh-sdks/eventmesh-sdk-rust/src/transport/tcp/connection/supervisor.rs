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

//! 负责 TCP 建连、`HELLO` 握手以及断线重连监督。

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

/// `LISTEN` 必须在订阅重放之前完成。只有等最后一条重放订阅也收到成功响应后，
/// 当前 socket 才算真正就绪，允许用户侧发起新的订阅变更并重置重试预算。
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
    /// 串行发布许可只作用于当前这一代 socket；重连之后，上一个持有者可能仍带着已匹配的 ACK 挂起。
    pub(super) publish_gate: Option<Arc<Semaphore>>,
    /// 仅归属当前 generation；一次已经成功恢复的投递失败，绝不能覆盖后续会话真正的终止原因。
    pub(super) delivery_failure: Option<DeliveryFailure>,
    pub(super) deliveries: DeliveryProgress,
}

/// 单条 socket 上 Consumer 推送的处理进度，按接收顺序从 1 开始编号。
/// `flushed` 的发送端留在连接状态中，连接切换时替换掉它就能立刻唤醒旧的 `drain()` 等待。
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

    /// 被取消的 RPC 可能会在 supervisor 来得及递增 generation 之前，就同步让当前 socket 失效。
    pub(super) fn is_active(&self) -> bool {
        self.phase != SocketPhase::Disconnected && !self.socket_cancel.is_cancelled()
    }
}

/// 跨所有 socket 代际持有连接配置、通信通道以及共享生命周期状态。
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

/// shutdown 可能会与失败 socket 的取消发生竞态：
/// 如果该 socket 已经记录了终态错误，需要原样保留；但如果只是正在恢复中的临时错误，
/// 调用方主动停止时应当干净退出，而不是把未决的临时错误报出来。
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
        // 只有被主动取消打断的 socket 才算干净退出；最后一次重放 socket 上的
        // EOF 或 I/O 失败说明恢复预算已经耗尽。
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
    // 只保留最后一条 socket 的 I/O 错误；如果跨重试保留更早的 I/O 错误，
    // 会把最后一次建连或 HELLO 的真实失败原因掩盖掉。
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
            // 在进入退避或发起下一次 HELLO 之前先消耗掉 driver 释放旧 socket，
            // 让服务端能够感知断连并重新投递未 ACK 的消息。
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
                // Producer 在 HELLO 成功后即算恢复；而 Consumer 在 HELLO 到最后一条
                // 订阅重放 ACK 之间可能连续断掉多条 socket，在全部完成前都算作同一次恢复周期。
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
            // 两次 socket driver 交替期间，唯一的发送端处于空闲状态，
            // 趁新连接还没开始往里推消息，把整个有界入站队列先清空。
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
                        // 即使 Consumer 当前还在处理上一条旧 socket 的推送，也要把最新代际写入 watch 通道。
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
mod tests;
