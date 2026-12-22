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

//! TCP Producer 实现。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tracing::warn;

use crate::config::TcpConfig;
use crate::error::{Error, Result};
use crate::handler::Handlers;
use crate::message::{Message, PublishReceipt};
use crate::transport::task::BackgroundTask;
use crate::transport::tcp::connection::{DeliveryFailure, InboundQueue, TcpConnection};
use crate::transport::tcp::delivery::dispatch;
use crate::transport::tcp::frame::{Command, UserAgent};
use crate::transport::tcp::message;
use crate::NotificationHandler;

/// 基于 TCP 协议的 Producer。
///
/// 通过 [`crate::tcp::TcpClient::producer`] 创建：内部会建立 TCP 连接、完成 `HELLO` 握手
/// （角色为 `pub`）并启动后台心跳任务。
///
/// 发布、广播和 Request/Reply 在消息入队前都会同时检查可选的
/// [`TcpConfig::with_max_event_size`] 内容上限以及 4 MiB 的单帧上限；超出任意限制都会直接返回
/// [`Error::InvalidArgument`]，不会影响其他在途请求，也不会关闭 socket。
/// 原生消息中空白的业务序列号和唯一 ID 会从线协议 header 和 body 中省去。
///
/// 若为 Producer 配置了通知 handler，只有未匹配到挂起请求的成功响应会交给它处理。
/// 未匹配的错误响应会被丢弃。通知处理成功后只回发 ACK。该 handler 在断线重连后继续工作，
/// 但一旦显式 shutdown 或遇到终态连接故障，正在执行的 handler 会被取消且不发 ACK。
#[must_use = "dropping the producer closes its TCP connection"]
pub struct TcpProducer {
    conn: Arc<TcpConnection>,
    request_timeout: Duration,
    responses: Option<Mutex<BackgroundTask<Result<()>>>>,
}

impl TcpProducer {
    /// 连接 EventMesh TCP 端点并完成 `HELLO` 握手。
    ///
    /// 配置中的重连策略控制发生 I/O 失败后是否自动重连（默认开启）。
    pub(crate) async fn connect(
        config: TcpConfig,
        group: impl Into<String>,
        handler: Option<impl NotificationHandler>,
    ) -> Result<Self> {
        let group = group.into();
        crate::config::validate_group("producer", &group)?;
        let user_agent = UserAgent::from_role(&config, group, "pub")?;
        let request_timeout = config.request_timeout();
        let (conn, inbound, _) = TcpConnection::connect(config, user_agent).await?;
        let responses = handler
            .map(|handler| Mutex::new(spawn_response_driver(conn.clone(), inbound, handler)));
        Ok(Self {
            conn,
            request_timeout,
            responses,
        })
    }

    /// 发布一条消息并等待服务端 ACK。
    ///
    /// 可通过 [`TcpConfig::with_serialized_publish`] 将当前 Producer 限制为同时只允许一条在途发布，
    /// 排队等待发送机会的时间会计入请求超时预算。无论服务端返回成功还是失败 ACK，SDK 都会校验
    /// 回显的事件 ID 是否与原生帧序列号（或 CloudEvent 的 `id`）一致；若存在 CloudEvent `source`
    /// 也会一并核对。未回显这些字段的 ACK 则仅依据帧序列号匹配。如果身份字段不匹配或重复，会返回
    /// [`Error::Protocol`]；这种情况或发出后超时都会使投递结果处于不确定状态，SDK 绝不会自动重试。
    ///
    /// 若希望与 Java TCP 示例行为保持一致，请将 `msgtype` 设为 `persistent`（原生属性或
    /// CloudEvent 扩展均可）。转发 CloudEvent 时会自动保留该扩展，转发原生消息则需显式设置。
    ///
    /// CloudEvents 必须提供合法的 URI 引用作为 `source`、非空白的 `subject`、合法 JSON 负载，
    /// 以及 `datacontenttype = application/cloudevents+json`。文本和字节负载都必须是完整的
    /// JSON 文档（例如 JSON 字符串值可使用 `serde_json::json!("created")`）。整数扩展必须能放进
    /// `i32`，更大的整数请使用十进制字符串。非法负载或超范围整数会返回 [`Error::InvalidMessage`]。
    pub async fn publish(&self, message: impl Into<Message>) -> Result<PublishReceipt> {
        let message = message.into();
        let expected = message::PublishIdentity::from(&message);
        let package = message::encode_outbound(
            message,
            Command::AsyncMessageToServer,
            self.conn.max_event_size(),
        )?;
        let response = self.conn.io(package, self.request_timeout).await?;
        expected.check_ack(&response)?;
        PublishReceipt::from_response(
            message::response_from_pkg(&response),
            "TCP operation failed",
        )
    }

    /// 广播一条消息，只等待其刷入本地 socket，不等待服务端 ACK。
    ///
    /// 排队和写入共享 TCP 控制超时预算；写失败或超时无法确定服务端是否已经收到该消息。
    /// CloudEvents 的格式要求与 [`Self::publish`] 相同。
    pub async fn broadcast(&self, message: impl Into<Message>) -> Result<()> {
        let package = message::encode_outbound(
            message.into(),
            Command::BroadcastMessageToServer,
            self.conn.max_event_size(),
        )?;
        self.conn.send_and_flush(package).await
    }

    /// 发送一条 Request/Reply 消息，并按配置的默认请求超时等待回复。
    ///
    /// SDK 本地默认最多等待 20 秒；而 Runtime 1.12.0 会使用消息里的 `ttl`（毫秒）控制 broker
    /// 请求超时，未设置时默认 3 秒。可通过 [`crate::EventMeshMessage::with_ttl_millis`] 或
    /// CloudEvent 的 `ttl` 扩展单独配置。
    ///
    /// 返回的 [`Message`] 变体取决于回复实际使用的线协议，与请求变体无关。CloudEvents 的要求与
    /// [`Self::publish`] 一致，但有一处例外：整数类型的 `ttl` 可以使用完整的 `i64` 范围
    /// （SDK 会将其转为十进制字符串再发给 Java Runtime）；布尔值或无法解析为 `i64` 毫秒数的字符串
    /// 会返回 [`Error::InvalidMessage`]。
    ///
    /// driver 会在把匹配到的响应交给调用方之前先尝试回发 ACK。如果写 ACK 失败，对应 socket
    /// 会关闭，但只要仍在原超时截止时间内，调用方依然能拿到这条已经收到的响应。
    ///
    /// 回复缺失或包含未知 `protocoltype` 返回 [`Error::Protocol`]；未开启 `cloud_events` feature
    /// 却收到 CloudEvent 返回 [`Error::Unsupported`]。JSON 反序列化失败（如原生消息的 `body` 是数字）
    /// 返回 [`Error::Codec`] 并保留原始错误。帧体类型不符、原生消息缺少 `body` 或 `ttl` 字符串
    /// 无法解析时返回 [`Error::InvalidMessage`]。
    pub async fn request_reply(&self, message: impl Into<Message>) -> Result<Message> {
        self.request_reply_with_timeout(message, self.request_timeout)
            .await
    }

    /// 发送一条 Request/Reply 消息，并在单次调用指定的 `timeout` 内等待回复。
    ///
    /// 该参数只覆盖本地等待时间，broker 侧的请求超时仍由消息 `ttl` 决定（详见 [`Self::request_reply`]）。
    ///
    /// 返回结果会原样保留回复的协议方言和负载，不会在原生消息与 CloudEvents 之间自动转换。
    /// 不允许传入零超时；CloudEvents 的要求与 [`Self::request_reply`] 相同。
    pub async fn request_reply_with_timeout(
        &self,
        message: impl Into<Message>,
        timeout: Duration,
    ) -> Result<Message> {
        if timeout.is_zero() {
            return Err(Error::InvalidArgument(
                "request/reply timeout must be greater than zero".into(),
            ));
        }
        let package = message::encode_outbound(
            message.into(),
            Command::RequestToServer,
            self.conn.max_event_size(),
        )?;
        let response = self.conn.io(package, timeout).await?;
        message::decode_message(&response)
    }

    /// 通知连接停止，并取消正在执行的推送通知 handler。
    /// 如需等待清理完成并获取终态错误（包括禁用重连时已完成 handler 产生的失败），请再 `await`
    /// [`Self::join`]。空闲 socket 会获得最多 `100 ms` 或控制超时（取较小值）来刷出 `GOODBYE`，
    /// 不会等待服务端响应。
    pub fn shutdown(&self) {
        self.conn.shutdown();
    }

    /// 等待底层连接及可选的推送通知 handler 彻底停止。
    ///
    /// 只有首个完成的 `join()` 会收到终态结果，其余并发或后续调用即便 Producer 已失败也都会返回
    /// `Ok(())`。取消本次 `join()` 等待不会丢失待上报的错误，留给下一次 `join()` 返回。
    ///
    /// 终态错误归类：
    /// - 服务端重定向会结束会话，并在 [`Error::TcpRedirect`] 中返回目标地址。
    /// - 重连在建连或 `HELLO` 阶段耗尽重试时，返回 [`Error::TcpReconnect`] 并保留最后一次错误
    ///   （除非已有优先级更高的投递或心跳失败）。
    /// - 已建立的 socket 在没有剩余重试次数时失败，按相同优先级返回原始 I/O、帧解码或写超时错误。
    /// - 若禁用重连或重试耗尽，推送响应解码失败会返回原始解码错误，通过 [`Error::handler`]
    ///   包装的应用错误也会保留原始 source。
    /// - 心跳被拒绝或连续两次心跳无响应会触发重连；若重连被禁用或耗尽，则分别返回
    ///   [`Error::Server`] 或 [`Error::Timeout`]。
    pub async fn join(&self) -> Result<()> {
        match &self.responses {
            Some(driver) => self.conn.join_driver(&mut *driver.lock().await).await,
            None => self.conn.wait_for_shutdown().await,
        }
    }
}

fn spawn_response_driver(
    connection: Arc<TcpConnection>,
    inbound: Arc<InboundQueue>,
    handler: impl NotificationHandler,
) -> BackgroundTask<Result<()>> {
    let handlers = Handlers::notifications(handler);
    BackgroundTask::new(tokio::spawn(async move {
        let result = loop {
            let delivery = tokio::select! {
                biased;
                _ = connection.cancelled() => break Ok(()),
                delivery = inbound.recv() => match delivery {
                    Some(delivery) => delivery,
                    None => break Ok(()),
                },
            };
            let generation = delivery.generation;
            let handled = tokio::select! {
                biased;
                _ = connection.cancelled() => break Ok(()),
                result = dispatch(delivery, &connection, &handlers, Command::ResponseToClientAck) => result,
            };
            if let Err(error) = handled {
                if let DeliveryFailure::Permanent(error) = error {
                    if connection.is_generation_active(generation).await {
                        break Err(error);
                    }
                    continue;
                }
                warn!(%error, "publisher push delivery failed without ACK");
                if let Err(error) = connection.request_reconnect(generation, error).await {
                    break Err(error);
                }
            }
        };
        connection.stop_io();
        result
    }))
}
