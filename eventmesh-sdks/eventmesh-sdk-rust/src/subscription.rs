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

//! 各传输层共用的订阅声明定义。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// 一条待注册的订阅配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[must_use]
pub struct Subscription {
    /// 要订阅的 Topic 名称。
    pub topic: String,
    /// 消息在同组消费者之间的分发模式（集群或广播）。
    #[serde(rename = "mode")]
    pub delivery_mode: DeliveryMode,
    /// 消息投递语义（异步通知或同步 Request/Reply）。
    #[serde(rename = "type")]
    pub delivery_type: DeliveryType,
}

impl Subscription {
    /// 为指定 `topic` 创建一个默认的集群异步订阅。
    pub fn new(topic: impl Into<String>) -> Self {
        Self {
            topic: topic.into(),
            delivery_mode: DeliveryMode::Cluster,
            delivery_type: DeliveryType::Async,
        }
    }

    /// 设置消费者分发模式。
    pub fn with_delivery_mode(mut self, delivery_mode: DeliveryMode) -> Self {
        self.delivery_mode = delivery_mode;
        self
    }

    /// 设置消息投递语义（同步/异步）。
    pub fn with_delivery_type(mut self, delivery_type: DeliveryType) -> Self {
        self.delivery_type = delivery_type;
        self
    }

    #[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
    pub(crate) fn validate(&self) -> crate::Result<()> {
        if self.topic.trim().is_empty() {
            return Err(crate::Error::InvalidArgument(
                "subscription topic must not be empty".into(),
            ));
        }
        Ok(())
    }
}

impl fmt::Display for Subscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Subscription(topic={}, mode={}, type={})",
            self.topic, self.delivery_mode, self.delivery_type
        )
    }
}

/// 消费者分发模式。
///
/// 同一个消费组、同一个 Topic 下的所有 gRPC 订阅者应保持模式一致：
/// 在 Runtime 1.12 中，每个节点在最后一个订阅者离线之前，都会一直沿用首个注册者的分发模式，
/// 即使后续加入的客户端指定了不同的模式也不会生效。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DeliveryMode {
    /// 广播模式：要求 Runtime 向该 Topic 选中的所有订阅者投递消息。
    ///
    /// 对于 gRPC 流与 Webhook，Runtime 1.12 会优先筛选与自身 IDC 一致的订阅者，
    /// 仅当本 IDC 下无匹配订阅者时才回退到全部 IDC。请确保同组订阅者的
    /// [`Identity::with_idc`](crate::config::Identity::with_idc) 配置协调一致（区分大小写）。
    #[serde(rename = "BROADCASTING")]
    Broadcast,
    /// 集群模式：每条事件仅投递给消费组内的一个消费者。
    #[serde(rename = "CLUSTERING")]
    Cluster,
}

impl DeliveryMode {
    /// 返回 EventMesh 协议线级字符串值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Broadcast => "BROADCASTING",
            Self::Cluster => "CLUSTERING",
        }
    }
}

impl fmt::Display for DeliveryMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DeliveryMode {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "BROADCASTING" => Ok(Self::Broadcast),
            "CLUSTERING" => Ok(Self::Cluster),
            other => Err(Error::InvalidArgument(format!(
                "unknown DeliveryMode: {other}"
            ))),
        }
    }
}

/// 消费者投递语义。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DeliveryType {
    /// 带确认的异步通知投递。
    #[serde(rename = "ASYNC")]
    Async,
    /// 同步 Request/Reply 投递。
    #[serde(rename = "SYNC")]
    Sync,
}

impl DeliveryType {
    /// 返回 EventMesh 协议线级字符串值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Async => "ASYNC",
            Self::Sync => "SYNC",
        }
    }
}

impl fmt::Display for DeliveryType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DeliveryType {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "ASYNC" => Ok(Self::Async),
            "SYNC" => Ok(Self::Sync),
            other => Err(Error::InvalidArgument(format!(
                "unknown DeliveryType: {other}"
            ))),
        }
    }
}

#[cfg(all(test, any(feature = "grpc", feature = "http-client", feature = "tcp")))]
mod tests;
