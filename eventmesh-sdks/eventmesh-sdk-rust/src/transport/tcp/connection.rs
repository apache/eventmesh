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

//! TCP 连接引擎——整个 TCP 传输层的核心。
//!
//! 对应 Java SDK 的 `TcpClient` 抽象基类：负责管理 TCP socket、读写循环、心跳，
//! 以及通过 driver 独占的 map（按 socket 代际、响应命令和 `seq` 索引）完成请求-响应关联。
//!
//! ## 自动重连
//!
//! 开启自动重连（默认行为）后，一旦发生 I/O 错误或服务端主动断连，后台任务会自动重新建立
//! TCP 连接并完成 `HELLO` 握手。Consumer 在建连时会拿到一个 watch 通道，用于在 `HELLO`
//! 成功后重放订阅。对 Producer 而言，`HELLO` 成功就会重置重试次数预算和退避时间（backoff）；
//! 对 Consumer 而言，则必须等 `LISTEN` 和所有待重放订阅都成功后才会重置预算和退避时间。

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

/// 出站与入站消息队列的默认通道容量。
pub(super) const CHANNEL_CAPACITY: usize = 256;

fn deadline_after(timeout: Duration) -> Result<tokio::time::Instant> {
    tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| Error::InvalidArgument("TCP timeout is too large".into()))
}

/// 服务端推送包及其所属接收 socket 的代际标识。
pub(crate) struct InboundPackage {
    pub(crate) generation: u64,
    /// 在当前 Consumer socket 上的接收序号（Producer 侧推送固定为 0）。
    pub(super) position: u64,
    pub(crate) package: Package,
}

/// 对应角色是这个队列的唯一消费者；即使该角色正挂起在 handler 或重放逻辑里，
/// supervisor 也可以在切换 socket 间隙清空队列里积压的旧推送。
pub(super) struct InboundQueue(std::sync::Mutex<mpsc::Receiver<InboundPackage>>);

impl InboundQueue {
    fn channel(capacity: usize) -> (mpsc::Sender<InboundPackage>, Arc<Self>) {
        let (tx, rx) = mpsc::channel(capacity);
        (tx, Arc::new(Self(std::sync::Mutex::new(rx))))
    }

    pub(super) async fn recv(&self) -> Option<InboundPackage> {
        // 只在 poll 瞬间加锁；如果在等消息期间一直拿着锁，会阻塞空闲 socket 的清理。
        std::future::poll_fn(|cx| self.0.lock().expect("TCP inbox poisoned").poll_recv(cx)).await
    }

    fn discard_pending(&self) {
        let mut queue = self.0.lock().expect("TCP inbox poisoned");
        while queue.try_recv().is_ok() {}
    }
}

/// 按错误发生的环节分类：handler 自己返回的编解码错误走普通处理恢复流程，
/// 但回复本身无法编码属于不可恢复的终态错误。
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

/// 已建立连接的 TCP 传输句柄。
///
/// 通过 [`TcpConnection::connect`] 创建，内部会完成 TCP 建连与 `HELLO` 握手，
/// 并启动后台任务负责所有读写和心跳；开启自动重连后，故障时也会由后台任务自动重连。
///
/// 需要一问一答的 RPC（按 header 中的 `seq` 匹配响应）可调用 [`TcpConnection::io`]；
/// 不等待服务端 ACK 的单向写出可调用 [`TcpConnection::send_and_flush`]。
pub struct TcpConnection {
    /// 出站通道：把待发送的包投递给后台发送循环。
    outbound_tx: mpsc::Sender<OutboundCommand>,
    /// 非阻塞取消通道，用于通知 driver 清理独占的 pending map。
    pending_cancel_tx: mpsc::UnboundedSender<PendingKey>,
    /// 用于把出站入队提交与连接拆除串行化。
    state: Arc<Mutex<ConnectionState>>,
    /// 只有显式 shutdown 才会取消 Producer 已经提交的操作。
    shutdown: CancellationToken,
    /// 供后台任务在不作废已投递结果的前提下停止 I/O。
    cancel: CancellationToken,
    /// 允许 Consumer 在当前 socket 排空在途投递期间提前禁止后续重连。
    stop_reconnect: CancellationToken,
    reconnect_enabled: bool,
    /// 控制类 RPC 与 socket 写入共用的超时预算；业务请求使用各自传入的独立超时。
    control_timeout: Duration,
    max_event_size: Option<usize>,
    /// 后台连接任务句柄。
    join: Mutex<BackgroundTask<Result<()>>>,
}

impl TcpConnection {
    /// 连接服务端、完成 `HELLO` 握手，并启动后台 I/O 与心跳任务。
    ///
    /// `connect_timeout` 限制底层建连耗时，`control_timeout` 限制 `HELLO` 响应耗时，
    /// 与 Java 侧区分 1 秒 Netty 建连超时和 20 秒协议请求超时的设计一致。
    ///
    /// 配置中的 `reconnect` 决定发生 I/O 错误后是否自动重连；开启后后台任务会按指数退避重连。
    ///
    /// 队列接收端从一开始就交给调用方角色持有：Producer 只有在配置了 handler 时才会保留
    /// inbox，且永远不需要订阅重放事件。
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

        // 首次建连和 HELLO 失败直接返回给调用方；首个 socket 就绪之后，
        // 后续的所有重连尝试统一由 supervisor 接管。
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

    /// 取消这个 token 会立刻中止退避等待与重连 `HELLO`，但不会打断当前 socket 上
    /// 正在进行的回复或 ACK；完整 shutdown 会同时取消两者。
    pub(super) fn stop_reconnect_token(&self) -> CancellationToken {
        self.stop_reconnect.clone()
    }

    /// 发送一个请求，并在 `timeout` 内等待同一条 socket 上返回匹配命令和序列号的响应。
    ///
    /// 对应 Java 的 `TcpClient.io()`。
    pub async fn io(&self, pkg: Package, timeout: Duration) -> Result<Package> {
        self.io_at_generation(pkg, timeout, None).await
    }

    /// 控制类操作只有在收到服务端成功响应后才算完成。
    pub(super) async fn control(&self, pkg: Package) -> Result<()> {
        self.io_at_generation(pkg, self.control_timeout, None)
            .await
            .map(|_| ())
    }

    /// 发送 `LISTEN` 让当前 socket 可以开始接收推送。
    /// 只有在没有任何历史订阅需要重放时，`LISTEN` 自己就能标志恢复完成。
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

    /// 订阅重放只能在发起这次重放的同一代 socket 上执行。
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

        // 先预留通道容量，再持有生命周期锁完成挂起请求入队。连接拆除时也会先拿这把锁
        // 再递增 generation 并排空队列，这样因通道满而挂起等待的发送方，在旧连接拆除完成后
        // 绝不会把旧请求误塞进下一代新 socket。
        let user_mutation = expected.is_none()
            && matches!(
                response_cmd,
                Command::SubscribeResponse | Command::UnsubscribeResponse
            );
        // 在同一把锁下同时读取串行发布闸门（publish_gate）和对应的 generation。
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
            // 订阅变更一旦入队，服务端就可能在客户端看到 ACK 之前已经生效
            // （哪怕后续步骤在服务端报错）。因此出错或 future 被 drop 时直接作废当前 socket，
            // 由 supervisor 重连后按本地最后确认的订阅列表重放对齐状态。
            user_mutation.then(|| state.socket_cancel.clone().drop_guard())
        };

        let mut pending_cancellation =
            PendingCancellation::new(pending_key, self.pending_cancel_tx.clone());

        // 等待响应时沿用排队预留时的同一个 deadline，让背压等待也算在调用方的总超时预算内，
        // 而不是入队后再重新计时。
        // 请求提交后，响应归属权就交给 dispatcher：断连时未完成的 sender 会被 drop，
        // 但已经匹配完成的响应仍可被正常取走。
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
        // driver 在投递响应前已经把对应条目从 pending map 中移除了。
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

    /// 在原 socket 上先刷出可选的业务回复，再刷出对应的 ACK。
    /// 两次写入及其排队等待共享同一个控制超时预算。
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

    /// 对当前 socket 已接收的投递做快照，且不会在等待期间持有锁。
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
            // 已经确认的 topic 可能会跳过前面暂缓处理的推送；
            // 只有推进连续已完成的前缀水位，才能放行正在等待的 drain。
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

    /// 将包刷入本地 socket 后返回，不等待服务端 ACK。
    /// 排队和底层写入共享同一份超时预算；写入阶段超时会导致投递结果不确定。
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

        // 广播消息有可能在连接关闭前就已经完成刷写。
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

    /// 调用方可能正拿着订阅锁，或者本身就是需要等它执行完才能启动重放的旧 handler，
    /// 因此这里绝不能阻塞等待重放完成。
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

    /// 不发 `GOODBYE` 直接退役当前 socket，并返回能够承担恢复的最早 generation。
    /// 当前活跃 socket 的终态错误由 supervisor 统一上报。
    pub(super) async fn request_reconnect(
        &self,
        expected_generation: u64,
        error: DeliveryFailure,
    ) -> Result<u64> {
        let mut state = self.state.lock().await;
        if state.generation != expected_generation || state.phase == SocketPhase::Disconnected {
            // 在 handler 结束到拿到这把锁的间隙里，shutdown 可能已经把唯一的 socket 退役了；
            // 如果禁用了重连，此时必须由角色自己把错误报出来。
            if !self.reconnect_enabled {
                return Err(error.without_reconnect());
            }
            return Ok(state.generation);
        }
        // 取消 socket_cancel 会立刻使当前 socket 失效；保留它上次确认的 phase，
        // 以便 supervisor 正确核算重试次数。
        state.delivery_failure = Some(error);
        state.socket_cancel.cancel();
        Ok(state.generation.wrapping_add(1))
    }

    /// 在终态退出时唤醒排队中的发布方并打断推送 handler。
    /// supervisor 在重连期间会一直保留 outbound_rx，只有真正终态退出（包括非显式 shutdown）
    /// 时才会将其 drop。
    pub(super) async fn cancelled(&self) {
        tokio::select! {
            _ = self.cancel.cancelled() => {}
            _ = self.outbound_tx.closed() => {}
        }
    }

    /// 通知 supervisor 和 Producer 推送任务停止，不阻塞等待它们退出。
    /// 若 socket 当前空闲，driver 会尽力刷出一帧 `CLIENT_GOODBYE`。
    pub(super) fn shutdown(&self) {
        self.shutdown.cancel();
    }

    // 内部清理只能取消子 token，不能动到父级 shutdown token。
    pub(super) fn stop_io(&self) {
        self.cancel.cancel();
    }

    /// 等待角色自己的接收循环结束（包括可能正在发出的回复）。
    /// 即使接收循环 panic 了也必须释放底层 socket，并把两个任务的结果都保留到最后，
    /// 避免外层取消等待时把错误丢掉。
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

    /// 等待连接后台任务结束；即使本次 await 被取消，已产生的错误也会留给下一次调用。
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
