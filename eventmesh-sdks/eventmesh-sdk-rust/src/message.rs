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

//! 对外公开的 EventMesh 消息模型。
//!
//! 生产者可以直接接收 [`EventMeshMessage`]、[`Message`]，启用 `cloud_events` 后也可以直接传入
//! CloudEvent；消费者侧统一收到保留原始消息方言的 [`Message`]。各传输层会在内部把
//! [`EventMeshMessage`] 映射为各自的私有 Protobuf、HTTP 表单或 TCP JSON 表示。
//!
//! 原生消息将用户扩展属性与只读的 [`DeliveryContext`] 分离：发送端会忽略投递上下文，
//! 消费端则依靠原请求的上下文自动完成回复关联。CloudEvents 会保留其标准属性与扩展字段。
//! 两种格式都会透传存储插件属性，但解码时会一律丢弃 `passwd` 和 `token`。

#[cfg(feature = "cloud_events")]
use crate::error::Error;
use crate::error::Result;

pub use crate::model::{DeliveryContext, EventMeshMessage};

/// 标识 [`Message`] 中承载的事件方言类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MessageKind {
    /// EventMesh 原生消息模型。
    EventMesh,
    /// CNCF CloudEvent 标准消息。
    #[cfg(feature = "cloud_events")]
    CloudEvent,
}

/// EventMesh 公共事件消息枚举。
///
/// 此枚举刻意不实现 `serde::Serialize`：直接序列化枚举会产生 SDK 私有的带标签格式，
/// 与任何 EventMesh 协议的线级格式都不兼容。真正的 Protobuf、HTTP 表单或 TCP 帧编码
/// 均由选定的传输层在内部完成。
/// `Debug` 输出会省略消息体和扩展属性（含投递凭据），避免敏感数据泄漏到日志中。
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Message {
    /// EventMesh 原生消息信封。
    ///
    /// 通过 gRPC 发送原生消息时，负载必须是合法的 UTF-8 文本；如需传输任意二进制字节，请使用 CloudEvents。
    EventMesh(EventMeshMessage),
    /// 原生 CloudEvent 消息。
    ///
    /// Rust 的 CloudEvent 模型直接支持字符串、布尔和整数类型的扩展属性。
    /// 在 gRPC 协议下，URI、URI-reference、时间戳以及合法 UTF-8 的字节扩展会被解码为字符串；
    /// 非 UTF-8 的字节扩展会触发 [`Error::InvalidMessage`] 并中止订阅流。
    /// 如果需要在扩展字段中传输二进制数据，建议双方约定使用 Base64 字符串编码（此限制不影响消息体负载）。
    ///
    /// 解码收到的事件时会自动剥离 `passwd` 和 `token`；发送时会剥离 EventMesh 传输层与投递元数据，
    /// 以及空白的 `seqnum` 和 `bizseqno` 别名字段。回复消息时会自动根据当前请求恢复路由信息。
    /// 存储插件写入的扩展属性默认透传；如果转发前不想携带某个扩展，可先调用 `event.remove_extension(key)`。
    #[cfg(feature = "cloud_events")]
    CloudEvent(cloudevents::Event),
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EventMesh(message) => f
                .debug_struct("EventMesh")
                .field("topic", &message.topic())
                .field("unique_id", &message.unique_id())
                .finish_non_exhaustive(),
            #[cfg(feature = "cloud_events")]
            Self::CloudEvent(event) => {
                use cloudevents::AttributesReader;
                f.debug_struct("CloudEvent")
                    .field("id", &event.id())
                    .field("subject", &event.subject())
                    .finish_non_exhaustive()
            }
        }
    }
}

/// EventMesh 发布操作成功后的确认回执。
///
/// EventMesh 返回的非零状态码会以 [`crate::Error::Server`] 形式上报。
/// 注意：HTTP 发布返回错误码 `15` 时，Runtime 后续仍可能通过重试投递成功；
/// 对于 gRPC 批量发布，此回执仅表示 Runtime 已受理该批次，底层单条消息写入 Broker 时仍可能异步失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReceipt {
    /// 服务端可选返回的确认说明文本。
    pub message: Option<String>,
    /// 服务端响应时间戳（Unix 纪元以来的毫秒数，若服务端有返回）。
    pub server_time_millis: Option<i64>,
}

impl PublishReceipt {
    #[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
    pub(crate) fn from_response(
        response: crate::model::PublishResponse,
        fallback: &str,
    ) -> Result<Self> {
        response.ensure_success(fallback)?;
        Ok(Self {
            message: response.message,
            server_time_millis: response.time,
        })
    }
}

impl Message {
    /// 返回当前消息承载的方言类型。
    pub const fn kind(&self) -> MessageKind {
        match self {
            Self::EventMesh(_) => MessageKind::EventMesh,
            #[cfg(feature = "cloud_events")]
            Self::CloudEvent(_) => MessageKind::CloudEvent,
        }
    }

    /// 如果当前是原生 EventMesh 消息，返回其不可变引用。
    pub fn as_event_mesh(&self) -> Option<&EventMeshMessage> {
        match self {
            Self::EventMesh(message) => Some(message),
            #[cfg(feature = "cloud_events")]
            Self::CloudEvent(_) => None,
        }
    }

    /// 取出内部的原生 EventMesh 消息。
    ///
    /// 此方法不会静默将 CloudEvent 降级转换为 `EventMeshMessage`；如需处理 CloudEvent，
    /// 请直接使用支持该变体的传输层或分支匹配。
    pub fn into_event_mesh(self) -> Result<EventMeshMessage> {
        match self {
            Self::EventMesh(message) => Ok(message),
            #[cfg(feature = "cloud_events")]
            Self::CloudEvent(_) => Err(Error::Unsupported(
                "converting CloudEvent to EventMeshMessage loses CloudEvents semantics".into(),
            )),
        }
    }
}

impl From<EventMeshMessage> for Message {
    fn from(message: EventMeshMessage) -> Self {
        Self::EventMesh(message)
    }
}

#[cfg(feature = "cloud_events")]
impl From<cloudevents::Event> for Message {
    fn from(event: cloudevents::Event) -> Self {
        Self::CloudEvent(event)
    }
}
