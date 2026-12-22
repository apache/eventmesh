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

//! gRPC 消费者，支持流式（Stream）和 Webhook 两种模式。
//!
//! 本模块提供两种消费者类型：
//!
//! - [`GrpcStreamConsumer`] — 建立双向 gRPC 流，把收到的消息分发给通知、请求
//!   或混合模式的处理回调。底层流、接收循环和心跳都在后台任务中运行。
//! - [`GrpcWebhookConsumer`] — 轻量的纯 RPC 客户端，只负责向 Runtime 注册
//!   Webhook URL（Runtime 会通过 HTTP POST 把消息推到该地址）。自身不启动监听，
//!   也没有接收循环。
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

/// gRPC 流式消费者。
///
/// 建立双向 gRPC 流，将推送过来的消息分发给回调处理器，并在后台维护心跳。
/// 调用 [`shutdown`](Self::shutdown) 可通知后台任务停止。随后调用 [`join`](Self::join)
/// 等待任务结束并获取结果。单独调用 `join()` 不会发出停止信号。直接 drop 消费者会取消后台任务。
///
/// [`GrpcConsumerOptions::with_max_concurrent_handlers`] 用于限制同一时间并发派发给
/// 处理器的消息数。默认值为 1，与 Java SDK 的串行处理及按序回复语义保持一致。
/// 调大该值允许并发消费，但回复顺序可能会打乱；每条回复依然通过携带的请求属性自行关联。
///
/// 新增订阅会复用当前已建立的流，而取消订阅会直接结束整条流。
/// 如果不同 Topic 需要各自独立的生命周期，请拆分成多个独立的消费者实例。
/// 如果同一个 [`GrpcChannel`]（或其克隆）上已有另一条流占用了相同的消费者组和 Topic，
/// 建流或追加订阅都会返回 [`Error::Unsupported`]，切换投递模式也无法绕开该冲突。
///
/// 开启 `cloud_events` feature 后，推送消息会保留 CloudEvents 0.3 和 1.0 的原始版本；
/// 遇到未知版本时会以 [`Error::Unsupported`] 终止当前流。
/// 若对端未设置 Protobuf 的 `data`，解码后 `data()`、`dataschema()` 和
/// `datacontenttype()` 均为 `None`，即使对端传入了 schema 和内容类型。
/// 如果对端会把纯文本错标成 JSON，可在开启 `cloud_events` 时配置
/// `GrpcConsumerOptions::with_json_text_fallback(true)`。回发这类消息前，请先把
/// content type 改成 `text/plain`，否则携带非法 JSON 文本的回复会让流以
/// [`Error::InvalidMessage`] 失败。需要指定回复所用的生产者组时，可使用
/// [`GrpcConsumerOptions::with_reply_producer_group`]。
///
/// # 示例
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
    /// 将所有业务消息都按普通通知处理，忽略订阅配置中的投递类型。
    /// 该模式下处理器无法发送业务回复，reply producer group 不会被使用，可以留空。
    /// 如果只想处理请求请用 [`Self::open_requests`]；如果业务需要同时区分通知和请求，
    /// 请用 [`Self::open_mixed`]。
    ///
    /// 初始订阅列表至少包含一条记录，且 Topic 不能重复；后续可通过
    /// [`subscribe`](Self::subscribe) 动态追加 Topic。同时支持单线程和多线程 Tokio
    /// 运行时，但需要保持通道所属运行时持续存活，以驱动流和后台任务。
    /// 建流阶段最多等待 15 秒接收服务端响应头，超时返回 [`Error::Timeout`]。
    ///
    /// 建流返回成功并不代表服务端已经确认接受订阅；如果驱动任务后续收到服务端拒绝，
    /// 会通过 [`join`](Self::join) 报告 [`Error::Server`](crate::Error::Server)。
    pub async fn open<H: NotificationHandler>(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<Self> {
        Self::start(channel, options, subscriptions, Notifications(handler)).await
    }

    /// 将所有业务消息都按请求处理，忽略订阅配置中的投递类型。
    ///
    /// SDK 会自动还原原请求的路由属性，并在回复是 CloudEvent 且缺少 subject 时自动补齐。
    /// 业务属性完全取自回调返回的回复消息；未显式设置的业务 ID 和 TTL 则沿用常规 gRPC
    /// 发送默认值。由于 Java Runtime 不会为单条 gRPC 请求打专属标记，如果上游同时会发
    /// 普通通知，请改用 [`Self::open_mixed`]。
    /// 流的接收确认与关闭行为与 [`Self::open`] 一致。
    pub async fn open_requests<H: RequestHandler>(
        channel: GrpcChannel,
        options: GrpcConsumerOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<Self> {
        Self::start(channel, options, subscriptions, Requests(handler)).await
    }

    /// 打开同时承载通知和请求的混合模式流。
    ///
    /// 每条业务消息都会交给回调处理一次：返回 `Ok(Some(reply))` 表示按当前请求的路由
    /// 发回一条业务回复；返回 `Ok(None)` 表示作为通知处理完毕。回复消息的属性处理规则同
    /// [`Self::open_requests`]。一旦回调返回错误，流会立即停止并将该错误上报给
    /// [`Self::join`]。控制帧不会进入业务回调。
    ///
    /// 请通过与发布方约定的 Topic 或业务字段来区分请求与通知，订阅类型和服务端关联字段
    /// 都不足以可靠地判定一条消息是不是请求。对真正的请求返回 `None` 会让调用方一直等到超时。
    /// 并发度控制和关闭语义同 [`Self::open`]。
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

    /// 向当前活跃的流追加一条订阅。
    ///
    /// 返回 `Ok(())` 只表示订阅请求已经顺利入队，不代表 Runtime 已经接受；
    /// 与 [`open`](Self::open) 一样，Runtime 拒绝会在 [`join`](Self::join) 中体现。
    /// 写队列已满时会等待可用容量，等待超过 `request_timeout` 返回 [`Error::Timeout`]。
    /// 流已关闭时返回 [`Error::ChannelClosed`]。
    /// 不支持修改已订阅 Topic 的消费模式或投递类型。新增 Topic 复用原流的处理器。
    pub async fn subscribe(&self, subscription: Subscription) -> Result<()> {
        self.subscriptions.subscribe(subscription).await
    }

    /// 通过一次 RPC 注销当前跟踪的所有 Topic，并结束这条流。
    ///
    /// 在 Runtime 侧，取消任意 Topic 都会关闭整条共享流；需要独立生命周期的 Topic
    /// 请使用各自独立的消费者。之后请调用 [`join`](Self::join) 等待驱动任务和心跳任务退出。
    /// 立即重开替代流可能会短暂影响投递。
    /// 另外注意：Runtime 1.12 在处理退订时，即使客户端身份不同，也可能会连带关闭同一组里
    /// 共享相同 Topic 和投递模式的其他流。
    pub async fn unsubscribe_all(&self) -> Result<()> {
        self.subscriptions.end_stream().await
    }

    /// 通知流驱动任务和心跳任务开始停机。
    /// 驱动任务会停止派发新消息，但会等已经在跑的处理器执行完毕。
    /// 由于 Runtime 可能在处理器真正运行前就已经提交消费位点，停机瞬间在途的消息
    /// 有可能不会到达业务代码。
    /// 请先等待 [`join`](Self::join) 返回后再建替代流，同时确保并发中的退订调用也已完成
    /// 或被释放——已超时或被取消的退订请求仍可能在本地关闭之后才抵达 Runtime。
    pub fn shutdown(&self) {
        self.subscriptions.control.shutdown.cancel();
    }

    /// 等待流彻底关闭，并上报后台任务或传输层发生的错误。
    ///
    /// 心跳遇到致命错误（例如 Runtime 拒绝、权限不足这类永久性 gRPC 状态，或非法的控制响应）
    /// 时，也会一并触发驱动任务停机，并经由此方法返回。
    /// 如果既没有本地主动关闭，也没有成功执行退订，而远端却正常结束了流，会返回
    /// [`Error::ChannelClosed`]，此时需重新建流恢复消费。
    /// 如果心跳和驱动任务双双出错，[`Error::Cleanup`] 会把心跳错误放在 `operation` 里，
    /// 把驱动错误放在 `shutdown` 里。
    ///
    /// 当驱动任务捕获到处理器报错，或 Runtime 拒绝订阅/回复时，会立即停止派发新消息，
    /// 并等待已在执行中的处理器收尾。每条回复（包括停机期间）最多有一次配置好的请求超时时间
    /// 用于进入发送队列；如果确实有回复入队且响应流尚未关闭，驱动任务还会再给一次请求超时时间
    /// 等 Runtime 结束响应流（处理器或解码出错后同样适用）。这段收尾等待期间不会再派发新消息；
    /// 若读到任何业务帧，驱动会汇总打一条包含消费者组名和 `skipped_deliveries` 计数的告警日志
    /// （未读取的帧不计入该数量）。跳过这些消息本身不会让 `join()` 报错；已有错误优先于晚到的
    /// 拒绝或超时。注意该机制既不限制业务处理器本身的执行时长，也不保证 Broker 已最终落盘。
    ///
    /// 只有第一个完成返回的 `join()` 能拿到最终终止结果，其他并发或后续的 `join()` 即使在流失败后
    /// 也会返回 `Ok(())`。中途取消等待不会丢失任务所有权和待取结果：可以再次调用 `join()` 继续等待，
    /// 或者直接 drop 消费者以中止后台任务。
    pub async fn join(&self) -> Result<()> {
        let mut driver = self.driver_handle.lock().await;
        driver.wait().await;
        self.subscriptions.stop_stream();
        let mut heartbeat = self.heartbeat_handle.lock().await;
        heartbeat.wait().await;
        // 取出任一任务结果之后不能再有 await：防止等待心跳清理时被取消，
        // 导致已经捕获到的驱动任务错误白白丢失。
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

/// gRPC Webhook 消费者——轻量的纯 RPC 客户端。
///
/// 通过一元 gRPC RPC 向 Runtime 注册 Webhook URL。Runtime 会通过 HTTP POST
/// 把消息推送到已注册的地址，SDK 自身不会在 gRPC 通道上收消息。
/// 你可以开启 `http-server` feature 使用 SDK 内置的托管 Webhook 服务，也可以用自己的
/// HTTP 接口来承接推送。
///
/// 后台心跳任务负责维持订阅活性。调用 [`close`](Self::close) 可注销已确认的订阅并停止心跳；
/// [`shutdown`](Self::shutdown) 只会通知本地任务停机；[`join`](Self::join) 用于获取心跳的致命错误。
///
/// 如果注册或移除操作失败或中途被取消，请核实该组下每个 Topic 和 URL 的实际投递状态：
/// Runtime 可能已经改写了内部注册表，只是随后在重启消费者组时失败。
///
/// # 示例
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
/// // 保持运行，直到应用准备停止。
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
    /// 基于 `channel` 为指定非空白消费者组创建一个 Webhook 消费者。
    ///
    /// Runtime 会通过 HTTP 把事件推送到注册的 URL。你可以开启 `http-server` feature
    /// 使用 SDK 的托管 Webhook 服务，或者使用自定义 HTTP 端点。内部会启动后台心跳维持注册。
    /// 如果当前不在活跃的 Tokio 运行时中调用，会返回 [`Error::Config`]。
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

    /// 将一批异步订阅注册到指定的 HTTP Webhook URL。
    ///
    /// 单次调用内的 Topic 不能重复，也不支持修改已有 Topic 的消费模式、投递类型或 URL；
    /// 同一个 Topic 若需要对接多个独立 Webhook，请使用不同的消费者组。
    /// URL 必须是带可达主机名的绝对 HTTP(S) 地址，若指定端口则必须在 `1..=65535` 范围内，
    /// 非法 URL 会在真正发起注册前被拦截。
    /// Runtime 无法通过 Webhook 回传同步回复，因此只要包含任意同步订阅，整批注册都会直接返回
    /// [`Error::Unsupported`](crate::Error::Unsupported)。
    ///
    /// 若发生超时、取消或其他结果不确定的失败，新增 Topic 会保留在“待确认”占位状态且不发心跳。
    /// 只要 Runtime 返回的不是状态码 17，你可以用相同参数重试；状态码 17 通常意味着 Broker
    /// 侧重启消费者组失败，此时请先核对消费者组归属，用原始参数调用 [`unsubscribe`](Self::unsubscribe)
    /// 清理未确认的 Topic，待退订成功后再重新注册。
    /// 注意：延迟到达的旧注册请求仍有可能在退订完成之后才生效。
    ///
    /// gRPC Webhook 推送给回调的只有 CloudEvent 的 data 部分；如果要完整获取原事件及其属性，
    /// 请使用 [`GrpcStreamConsumer`]。
    /// 对于原生 Protobuf 消息，Runtime 1.12.0 在 POST 之前会把序列化后的 `Any` 转成文本，
    /// 非法 UTF-8 字节在回调收到之前就已经受损，历史 Protobuf 流量请继续留在原有消费方式上。
    pub async fn subscribe(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        self.subscriptions
            .subscribe(subscriptions.into_iter().collect(), webhook_url.into())
            .await
    }

    /// 从当初调用 [`subscribe`](Self::subscribe) 时的同一个 Webhook URL 上注销订阅。
    ///
    /// 传入的 Topic、URL、消费模式和投递类型必须与本地记录完全匹配。注意 Runtime 1.12
    /// 在执行退订时可能会一并清掉同组其他回调地址的心跳记录。
    /// 若本次退订结果不确定，受影响 Topic 的心跳会被暂停，你可以重试退订，或通过
    /// [`close`](Self::close) 清理已确认的注册。
    /// 在消费者关闭之后，仅允许对未确认的注册显式执行退订。
    pub async fn unsubscribe(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
        webhook_url: impl Into<String>,
    ) -> Result<()> {
        self.subscriptions
            .unsubscribe(subscriptions.into_iter().collect(), webhook_url.into())
            .await
    }

    /// 等正在发出的心跳落定、停止后续调度、按 URL 逐个注销已确认的订阅，
    /// 最后等待心跳后台任务退出。
    ///
    /// 注销失败的订阅会继续留在本地记录里，便于后续再次调用 `close()` 重试。
    /// 一旦开始关闭，不再接受任何新的订阅。即使之前已经调用过 [`shutdown`](Self::shutdown)
    /// 或 [`join`](Self::join) 已报错，也依然可以调用本方法清理。
    /// 当所有已确认的订阅都成功注销后，若仍有“原始注册请求可能已在服务端生效”的未确认订阅，
    /// 会返回 [`Error::UnconfirmedSubscriptions`]——它们不会被自动注销，请按需用原参数
    /// 显式调用 [`unsubscribe`](Self::unsubscribe) 尝试清理。
    ///
    /// 本方法内部会调用 [`Self::join`] 并上报尚未取走的心跳错误。如果等待中途被取消，
    /// 任务结果依然会保留。若此前已经完成过一次 `join()`，那么 `close()` 只会上报本次清理的结果。
    pub async fn close(&self) -> Result<()> {
        let unregister = self.subscriptions.close().await;
        combine_cleanup_results(unregister, self.join().await)
    }

    /// 仅通知本地心跳任务停止，不会向远端注销订阅。
    pub fn shutdown(&self) {
        self.subscriptions.control.shutdown.cancel();
    }

    /// 等待心跳任务退出并上报任务错误。
    ///
    /// 心跳或重放订阅期间遇到 Runtime 拒绝、永久性 gRPC 错误（例如权限不足）或非法响应时，
    /// 心跳任务会直接终止。
    /// 每次收到状态码 30 的心跳响应时，SDK 会打印告警并按 URL 逐批重放当前活跃的订阅。
    /// 如果某个 URL 遇到可重试的临时故障或超时，SDK 会继续处理剩余 URL 并保持心跳运行；
    /// 要触发下一次重放需要再次收到状态码 30。如果持续看到这类告警，请排查同一回调 URL 上
    /// 是否残留了旧客户端身份。
    ///
    /// 只有第一个完成返回的 `join()`（包括 [`Self::close`] 内部那次）会拿到任务结果；
    /// 其他并发或后续的 `join()` 调用即便在心跳失败后也会返回 `Ok(())`。
    /// 取消等待不会丢失任务所有权和待取结果：可再次调用 `join()` 继续等待，或 drop 消费者直接中止任务。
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
// 流接收循环驱动（后台异步任务，不对外暴露）
// ---------------------------------------------------------------------------

// 本地决定停止派发时（哪怕是因为处理器报错或帧解码失败），
// 响应流本身往往还是可读的。
enum StreamExit {
    Local(Result<()>),
    RemoteEof { during_shutdown: bool },
    TransportFailure(Error),
}

// 将两个强类型入口适配成与 `open_mixed` 一致的可选回复签名。
// 纯通知流可以直接跳过解码前对回复元数据的拷贝。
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

/// 当任务集已满时暂停从流上拉取新帧。已完成的任务在检查其结果前依然计入上限，
/// 从而避免串行模式下某个处理器失败后意外腾出名额继续派发下一条消息。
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

        // 先通知心跳和后续订阅停机，再去等在途处理器收尾。
        // 如果此时消费者被 drop，驱动任务及其 JoinSet 仍会被直接中止。
        shutdown.cancel();
        let mut pending = Ok(());
        while let Some(completed) = handlers.join_next().await {
            pending = pending.and(handler_result(completed, &mut reply_queued));
        }
        // 释放最后一个 sender 后 tonic 才能正常结束请求体；
        // 如果此时立刻丢弃响应流，可能会在已入队回复还没刷出前就 reset 掉 HTTP/2 流。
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
            // 绝不再去 poll 已经结束的流；明确的处理器报错优先于泛化的断连错误。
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
            // 晚到的拒绝帧依然需要上报，但绝不再派发任何新的业务消息。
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

/// 返回本次是否入队了回复，供停机阶段决定是否需要排空响应流。
/// 对端卡死时也不能让处理器在写队列满时无限干等。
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

/// 在处理器持有请求期间，只保留当前请求的回复路由和兜底 Topic，
/// 并原样保留底层的 Protobuf 属性类型。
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

/// 使用响应方自身凭据和当前请求的路由信息编码回复消息。
/// 只有 CloudEvent 回复才允许省略 subject（此时会回填原请求的 subject）。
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
