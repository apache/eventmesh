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

//! 原生 TCP 客户端 API。
//!
//! TCP 投递确认（ACK）帧会携带对应的 ACK 命令以及入站帧的原始序列号。
//! Java SDK 1.12 会在 ACK 中回显消息体，而 Rust SDK 发送的是空消息体且不带投递属性——
//! Runtime 仅凭会话与序列号即可关联 ACK。请求处理器的业务回复则通过独立的帧发回。

use crate::config::TcpConfig;
use crate::error::Result;
use crate::handler::{Handlers, NoHandler};
use crate::{NotificationHandler, RequestHandler};

pub use crate::transport::tcp::{TcpConsumer, TcpProducer};

/// 已完成配置校验的 EventMesh TCP 客户端。
///
/// 每个生产者/消费者角色都需要一个非空白的组名；传入空串或纯空白组名会在建连前
/// 直接返回 [`crate::Error::Config`]。
///
/// 如果在 `HELLO` 握手或消费者的初始 `LISTEN` 阶段收到服务端重定向，角色工厂方法会直接
/// 返回 [`crate::Error::TcpRedirect`]；会话建立后收到的重定向会终止当前会话，并通过对应
/// 角色的 `join()` 上报。SDK 不会自动跟随重定向到服务端通告的新地址。
#[derive(Clone)]
pub struct TcpClient {
    config: TcpConfig,
}

impl TcpClient {
    /// 校验 TCP 客户端配置；实际的网络连接会在调用各角色工厂方法时建立。
    pub fn new(config: TcpConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self { config })
    }

    /// 连接到 TCP 节点并创建一个生产者角色。
    pub async fn producer(&self, group: impl Into<String>) -> Result<TcpProducer> {
        TcpProducer::connect(self.config.clone(), group, None::<NoHandler>).await
    }

    /// 创建一个能够处理未匹配服务端推送响应的 TCP 生产者。
    ///
    /// 正常的 Request/Reply 响应仍归发起请求的 Future 所有，未匹配到挂起请求的推送才会交由此回调处理；
    /// 语义对应 Java TCP 客户端的 `registerPubBusiHandler`。
    pub async fn producer_with_handler(
        &self,
        group: impl Into<String>,
        notifications: impl NotificationHandler,
    ) -> Result<TcpProducer> {
        TcpProducer::connect(self.config.clone(), group, Some(notifications)).await
    }

    /// 创建一个用于接收异步投递与广播消息的 TCP 消费者。
    pub async fn consumer(
        &self,
        group: impl Into<String>,
        notifications: impl NotificationHandler,
    ) -> Result<TcpConsumer> {
        TcpConsumer::connect(
            self.config.clone(),
            group,
            Handlers::notifications(notifications),
        )
        .await
    }

    /// 创建一个用于处理 [`crate::DeliveryType::Sync`] 订阅的 TCP 消费者。
    /// 回调成功时必须返回回复消息，SDK 会先发出业务回复帧再发送 ACK。
    /// 如果回复消息无法编码，消费者会直接停止且两个帧都不会发送，原始错误通过 [`TcpConsumer::join`] 上报——
    /// 例如原生回复内容为空会报 [`crate::Error::InvalidMessage`]，超出 [`TcpConfig::with_max_event_size`]
    /// 或 4 MiB 单帧上限会报 [`crate::Error::InvalidArgument`]。
    pub async fn request_consumer(
        &self,
        group: impl Into<String>,
        requests: impl RequestHandler,
    ) -> Result<TcpConsumer> {
        TcpConsumer::connect(self.config.clone(), group, Handlers::requests(requests)).await
    }

    /// 创建一个同时处理单向通知和同步请求的 TCP 消费者。
    ///
    /// 具体派发到哪个回调由入站 TCP 命令决定：只有 `REQUEST_TO_CLIENT` 会调用请求处理器，
    /// 即便同组其他消费者用不同模式注册过该 Topic 也是如此。回复大小限制与失败行为同 [`Self::request_consumer`]。
    pub async fn consumer_with_requests(
        &self,
        group: impl Into<String>,
        notifications: impl NotificationHandler,
        requests: impl RequestHandler,
    ) -> Result<TcpConsumer> {
        TcpConsumer::connect(
            self.config.clone(),
            group,
            Handlers::both(notifications, requests),
        )
        .await
    }
}

#[cfg(test)]
mod tests;
