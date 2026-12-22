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

//! TCP Consumer 实现。
//!
//! [`TcpConsumer`] 通过 [`crate::tcp::TcpClient`] 构造：内部会建立 TCP 连接、
//! 完成 `HELLO` 握手（角色为 `sub`）、发送 `LISTEN_REQUEST`，并启动后台接收循环与心跳任务。
//! `LISTEN` 成功后，后续订阅变更均复用同一条连接。
//!
//! 公开的客户端与 Consumer API 见 [`crate::tcp`]。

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

/// 长生命周期的 TCP Consumer，由后台任务持有业务 handler。
///
/// 通过 [`crate::tcp::TcpClient::consumer`] 创建通知型消费者，
/// [`crate::tcp::TcpClient::request_consumer`] 创建请求/回复型消费者，
/// 或通过 [`crate::tcp::TcpClient::consumer_with_requests`] 同时处理两类消息。
///
/// 断线重连后，只有等 `LISTEN` 和订阅重放全部成功，订阅变更接口才会恢复可用。
/// 调用 [`shutdown`](Self::shutdown) 可通知后台任务停止。随后调用 [`join`](Self::join)
/// 等待任务结束并获取结果。单独调用 `join()` 不会发出停止信号。直接 drop 消费者会取消后台任务。
///
/// 注意：Java Runtime 的 TCP 清理线程会在投递发出 3 秒后自动确认未 ACK 的消息
/// （哪怕消息本身设了更长的 `ttl`），且这 3 秒包含在本地排队等待其他 handler 的时间。
/// 准备停机前，建议先调用 [`Self::unsubscribe_all`] 和 [`Self::drain`]，把本地已收到的投递处理完。
///
/// SDK 会根据入站命令选择对应的 handler；如果没有注册匹配的 handler，Consumer 会直接停止，
/// 既不发 ACK 也不重连。只有 `REQUEST_TO_CLIENT` 会发回业务回复：
/// - 原生回复的 `content` 不能为空（空白字符会被原样保留）；SDK 会自动还原当前请求的路由信息，
///   并用请求的业务序列号、唯一 ID 和 TTL 作为默认值，业务属性则取自 handler 返回的回复消息。
/// - CloudEvent 回复若未指定 `subject`，会继承当前请求的 topic；同时要求 `source` 为合法 URI 引用、
///   `subject` 非空白、负载为合法 JSON，且 `datacontenttype = application/cloudevents+json`。
///   所有整数类型扩展属性（包括从请求继承来的）都必须能放进 `i32`，更大的整数请改用十进制字符串。
/// - 如果回复无法编码，Consumer 会直接停止，不发回复也不发 ACK，且不会触发重连。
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
    /// 连接 EventMesh TCP 端点、完成 `HELLO` 握手（角色 `sub`）、发送 `LISTEN_REQUEST`
    /// 并启动后台接收循环。
    ///
    /// 配置中的重连策略控制发生 I/O 或投递失败后是否自动重连（默认开启）。
    /// 重连成功后，接收循环会先发送 `LISTEN_REQUEST`，再重放已确认的订阅列表。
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
                // 服务端重定向会让当前 socket 退役并丢弃挂起的 LISTEN；
                // 此时还没有构造出 Consumer 句柄供调用方通过 join() 获取终态错误，
                // 因此先取消后续重连，再等待连接任务返回真正的终止原因。
                conn.shutdown();
                conn.wait_for_shutdown().await?;
            }
            return Err(error);
        }
        debug!("LISTEN ok, entering receive loop");

        // 启动接收循环 driver。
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

    /// 订阅单个 topic，并在服务端确认后记录到本地状态。
    ///
    /// 重复订阅完全相同的配置是幂等的；如果要修改已生效 topic 的消费模式（mode）或投递类型
    /// （delivery type），必须先调用 [`Self::unsubscribe_all`]。新 topic 等待服务端确认期间，
    /// 已有 topic 的消息推送不会中断，而提前到达的新 topic 推送会暂存到确认完成后再处理。
    /// 注意：同一消费组内的其他会话也需要同步配合，Runtime 会一直保留该 topic 的初始配置，
    /// 直到组内最后一个会话退出该 topic。
    ///
    /// TCP 广播模式不支持同步投递（Sync）；如果缺少对应投递类型的 handler，会在发包前直接报错。
    /// 已入队的订阅变更一旦被拒绝、超时或取消，当前会话会关闭，后续重连只会恢复之前已经确认的订阅。
    /// 重连期间（新 socket 的 `LISTEN` 与重放完成前）调用本方法可能会返回 [`Error::ChannelClosed`]。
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
        // Java 侧的会话和消费组对同一个 topic 都只会保留首次订阅的配置。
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

    /// 取消当前 TCP 会话上的全部 topic 订阅。
    ///
    /// 如果会话已就绪且本地没有任何订阅，会直接成功返回。
    /// Java Runtime 会忽略取消订阅请求体，直接清空整个会话的订阅；若请求失败，本地订阅列表保持不变
    /// 以便后续重放。在响应返回前就已到达的推送可能会在本方法返回后才进入 handler，
    /// 切换业务状态前请先调用 [`Self::drain`]。
    /// 已入队的取消订阅请求若被拒绝、超时或取消，会关闭当前会话并按配置的重连策略处理。
    /// 重连期间在重放开始前调用本方法可能会返回 [`Error::ChannelClosed`]。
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

    /// 等待当前 socket 上已接收的所有投递处理完成（包括暂缓处理的推送以及正在执行的 handler）。
    /// 返回 `Ok(())` 表示对应的回复和 ACK 都已刷入本地 socket，但并不保证 Runtime 已经收到。
    ///
    /// 本方法只针对调用瞬间拍下的快照计数，不会关闭现有订阅。如果某个已确认 topic 在此之后收到新推送，
    /// 它可能会插队跑在等待订阅确认的旧推送前面；由于 handler 是串行执行的，这类后续推送也会拉长
    /// `drain()` 的等待时间。
    ///
    /// 优雅停机推荐顺序：先调用 [`Self::unsubscribe_all`]，再 `drain().await`，最后调用
    /// [`Self::shutdown`] 和 [`Self::join`]。注意快照之后 Runtime 仍可能发来迟到的推送。
    /// 如果 socket 尚未就绪，或在排空完成前发生 shutdown 或断连，会返回 [`Error::ChannelClosed`]；
    /// 恢复后的新 `drain()` 只覆盖新 socket 上的投递。
    ///
    /// 取消本次 `drain()` 等待不会中止后台消息处理，且对 handler 执行没有超时限制。
    /// 切勿在当前 Consumer 自己的 handler 内部 `await` `drain()`，否则会死锁。
    pub async fn drain(&self) -> Result<()> {
        self.conn.drain().await
    }

    fn ensure_running(&self) -> Result<()> {
        if self.shutdown.is_cancelled() {
            return Err(Error::ChannelClosed("TCP consumer is shut down".into()));
        }
        Ok(())
    }

    /// 停止自动重连，并通知接收循环 driver 退出。
    ///
    /// 队列里尚未开始处理的投递以及后续新推送都会被直接丢弃，不会发送 ACK；
    /// 如需把积压消息处理完再退出，请先调用 [`Self::drain`]。
    /// 当前正在运行的 handler 会允许执行完，driver 最多再等待一个控制超时，以便把它的回复和 ACK
    /// 刷到原 socket；若未能顺利刷出，[`Self::join`] 会上报该失败。
    /// 空闲 socket 会获得最多 `100 ms` 或控制超时（取较小值）来刷出 `GOODBYE`，且不会等待服务端回包。
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// 等待 Consumer 彻底停止，并上报终态的任务或传输层错误。
    ///
    /// 常见错误归类与优先级规则：
    /// - 服务端重定向会直接结束会话，并在 [`Error::TcpRedirect`] 中返回目标地址。
    /// - 重连阶段若在建连或 `HELLO` 处耗尽重试，返回 [`Error::TcpReconnect`] 并保留最后一次错误
    ///   （除非已有优先级更高的投递或心跳失败）。
    /// - 已建立的 socket 在没有剩余重试次数时失败，按相同优先级返回原始 I/O、帧解码或写超时错误。
    /// - 禁用重连或重试耗尽时，服务端拒绝的推送返回原始 [`Error::Server`]，畸形推送返回解码错误；
    ///   缺少匹配 handler 的推送返回 [`Error::Unsupported`]；本地编码失败返回原始错误；
    ///   回复超过配置事件大小上限或 4 MiB 帧上限返回 [`Error::InvalidArgument`]；
    ///   使用 [`Error::handler`] 包装的应用错误会保留原始 source。
    /// - 只有 `LISTEN` 和全部订阅重放都成功，才会清除上次断连记录的错误并重置重试预算。
    /// - `LISTEN` 或订阅重放被服务端拒绝或超时，会返回 [`Error::TcpReplay`]，附带
    ///   [`TcpReplayOperation`] 及底层错误；若重放过程中 socket 断开，则会按重连策略继续恢复。
    /// - 如果接收 driver 和底层连接任务同时出错，两个错误会一起保存在 [`Error::Cleanup`] 中。
    /// - 心跳被拒绝或连续两次心跳无响应会触发重连；若重连被禁用或耗尽，则分别返回
    ///   [`Error::Server`] 或 [`Error::Timeout`]。
    ///
    /// 只有首个完成的 `join()` 调用会拿到终态结果，其余并发或后续调用即便 Consumer 已失败也都会返回
    /// `Ok(())`。取消本次 `join()` 等待不会丢失任务所有权和待上报的错误，可以再次调用 `join()`，
    /// 或直接 drop Consumer 来中止。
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
// 接收循环 driver（内部后台任务，不对外公开）
// ---------------------------------------------------------------------------

/// 启动后台接收循环任务。
///
/// 负责把入站投递分发给匹配的 handler 并发送 ACK / 回复；
/// 断线重连后负责发送 `LISTEN` 并重放已确认的订阅列表。
/// 通道关闭意味着底层连接任务已经退出，具体退出原因（含重定向、重试耗尽等）由连接任务的结果携带。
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

                // 即使当前正在跑一个耗时 handler，或者 handler 自己想改订阅，
                // 后台订阅重放也必须能继续推进。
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
                        // 此时可能有 handler 正等着拿订阅控制锁，
                        // shutdown 时要立刻退出并释放锁，不等那个 handler 返回。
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

                // supervisor 退出时会同时关闭两个通道；这里通过 reconnect_rx 感知退出，
                // 这样正在进行的重放任务还能把自己的错误完整报出来。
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
        // 重放任务会监听 shutdown，因此进行中的 RPC 会被打断；
        // 但仍需把任务结果收完，避免把 handler 运行期间已经收到的服务端拒绝错误丢掉。
        while let Some(replay) = replays.join_next().await {
            let replay = replay_outcome(replay, &conn).await.map(|_| ());
            result = combine_cleanup_results(result, replay);
        }
        conn.shutdown();
        result
    })
}

/// 已退役的 socket 会直接丢弃挂起的 RPC。哪怕 shutdown 与重放发生竞态，
/// 原始错误与下一次重连尝试仍归 supervisor 负责。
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

/// 订阅变更互斥锁会保证同一时刻只有一处变更在执行；
/// 接收侧只需要知道当前 socket 上还有哪些 topic 尚未收到确认。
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

/// 如果已入队的订阅变更被中途 drop，会先退役对应 socket 再解除这里的阻塞门禁；
/// 实际分发时也会再次核对 generation，避免把失效连接的推送交给业务代码。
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
    // 已确认的 topic 可以跳过排在前面但被暂缓的推送；
    // 本次分发结束后，最早一条仍处于暂缓状态的推送决定了连续已完成前缀的上限。
    fn flushed_through(&self) -> u64 {
        self.deferred
            .front()
            .map_or(self.last_received, |(_, push)| push.position - 1)
    }

    /// 在每个 topic 内部维持 FIFO 顺序，同时允许已确认的 topic 绕过尚未确认 topic 的早到推送。
    /// 暂缓队列达到容量上限后不再从底层通道拉取，把背压留给有界的 socket inbox——inbox 溢出时会退役当前 generation。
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
            // 订阅确认可能和这条推送几乎同时到达；即使门禁已经打开，
            // 也先放进队列按既有顺序优先处理更早暂缓的推送。
            // 畸形帧或提取不出路由信息的帧交给常规解码器处理。
            let topic = message::delivery_topic(&delivery.package).unwrap_or_default();
            self.deferred.push_back((topic, delivery));
        }
    }
}

/// 在与订阅 RPC 共用的控制锁保护下，针对单个 generation 重放 `LISTEN` 和全部已确认订阅。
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
