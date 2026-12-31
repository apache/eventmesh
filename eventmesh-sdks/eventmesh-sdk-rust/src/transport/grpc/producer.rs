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

//! gRPC 生产者实现。

use std::time::Duration;

use tracing::debug;

use super::{codec, GrpcChannel};
use crate::config::validate_group;
use crate::error::{Error, Result};
use crate::message::{Message, PublishReceipt};
use crate::proto_gen::{PbCloudEvent, PbCloudEventBatch};
use crate::transport::validation::validate_nonempty_publish;

/// 复用共享通道的 gRPC 消息发布端。
///
/// 开启 `cloud_events` feature 后可发布 CloudEvents 0.3 和 1.0 事件。
/// 编码时保留事件声明的版本，分别使用 `schemaurl` 和 `dataschema` 传递 schema。
/// `seqnum` 缺失或为空白时会回退读取 HTTP 侧的 `bizseqno`；未声明 media type 的二进制数据
/// 会继续保持无类型状态；超出有符号 32 位整数范围的扩展值请改用十进制字符串。
/// 单条发布、批量发布和 Request/Reply 在真正发 RPC 前都会校验 JSON 数据合法性，
/// 非法 JSON 会直接返回 [`Error::InvalidMessage`]。如果需要转发来自 Java 侧、
/// 把纯文本错标成 JSON 的回复，请先将它的 content type 改为 `text/plain`。
pub struct GrpcProducer {
    channel: GrpcChannel,
    group: String,
}

impl GrpcProducer {
    /// 基于 `channel` 为指定非空白生产者组创建一个发布端实例。
    pub fn new(channel: GrpcChannel, group: impl Into<String>) -> Result<Self> {
        let group = group.into();
        validate_group("producer", &group)?;
        Ok(Self { channel, group })
    }

    /// 发布单条事件并等待 EventMesh 确认回执。
    pub async fn publish(&self, message: impl Into<Message>) -> Result<PublishReceipt> {
        let message = message.into();
        let kind = message.kind();
        let event = self.encode_publish(message)?;
        let response = self.channel.publish(event).await?;
        let receipt =
            PublishReceipt::from_response(codec::to_response(&response), "publish failed")?;
        debug!(?kind, "published event");
        Ok(receipt)
    }

    /// 通过 gRPC 批量接口发布一批非空且协议类型一致的消息。
    ///
    /// EventMesh 原生消息与 CloudEvents 不能混在同一批里，因为 Runtime 会为整批消息
    /// 选择单一协议适配器。
    /// 返回回执只确认 Runtime 已接收该批次，底层投递到 Broker 时单条消息仍可能异步失败。
    /// 若每条消息都需要独立确认结果，请使用 [`Self::publish`]。
    pub async fn publish_batch(
        &self,
        messages: impl IntoIterator<Item = impl Into<Message>>,
    ) -> Result<PublishReceipt> {
        let mut messages = messages.into_iter().map(Into::into).peekable();
        let kind = messages
            .peek()
            .ok_or_else(|| {
                Error::InvalidArgument("batch publish requires at least one message".into())
            })?
            .kind();
        let events = messages
            .map(|message| {
                if message.kind() != kind {
                    return Err(Error::Unsupported(
                        "mixed EventMesh and CloudEvents gRPC batches".into(),
                    ));
                }
                self.encode_publish(message)
            })
            .collect::<Result<Vec<_>>>()?;
        let response = self
            .channel
            .batch_publish(PbCloudEventBatch { events })
            .await?;
        PublishReceipt::from_response(codec::to_response(&response), "batch publish failed")
    }

    /// 发送请求事件，并按配置的默认请求超时时间等待回复。
    ///
    /// 返回的枚举变体由回复消息自身在协议上携带的格式决定，与请求变体相互独立；
    /// 若回复是 CloudEvent，需要开启 `cloud_events` feature。
    /// 业务回复需带有 `submessagetype=subscription_reply`，且 `seqnum` 和 `uniqueid` 至少一个非空。
    /// 此时 CloudEvent 将 `statuscode` 和 `responsemessage` 保留为业务扩展，原生消息则将它们
    /// 保存在 `DeliveryContext` 中。其他一元响应中的 `statuscode` 会按 Runtime 状态码检查。
    /// 如果 Java 把这类 CloudEvent 业务回复中的纯文本错标为 `application/json`，
    /// SDK 会保留原标签，并将无法解析为 JSON 的文本保留为 `Data::String`。
    /// 对端未设置 Protobuf `data` 时，解码后的 CloudEvent 不含正文、schema 和内容类型。
    /// 如果显式设置了原生或 CloudEvent 的 `ttl`，必须是 `1..=i32::MAX` 范围内的整数毫秒值；
    /// 该字段控制 Runtime 侧的请求超时，与调用方传入的 deadline 相互独立。
    pub async fn request_reply(&self, message: impl Into<Message>) -> Result<Message> {
        self.request_reply_with_timeout(message, self.channel.config.request_timeout())
            .await
    }

    /// 发送请求事件，并用单次操作指定的 gRPC deadline 等待回复。
    ///
    /// 回复解码规则与 [`Self::request_reply`] 一致，超时会返回
    /// [`Error::Timeout`](crate::Error::Timeout)。
    /// 传入 0 或超出 gRPC 可编码范围的超时时间会返回 [`Error::InvalidArgument`]。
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
        let message = message.into();
        validate_request_ttl(&message)?;
        let event = self.encode_publish(message)?;
        let response = self.channel.request_reply(event, timeout).await?;
        codec::decode_request_reply(response)
    }

    fn encode_publish(&self, message: Message) -> Result<PbCloudEvent> {
        match message {
            Message::EventMesh(message) => {
                validate_nonempty_publish(&message)?;
                codec::from_event_mesh_message(message, &self.channel.config, &self.group)
            }
            #[cfg(feature = "cloud_events")]
            Message::CloudEvent(event) => {
                codec::from_cloudevent(event, &self.channel.config, &self.group)
            }
        }
    }
}

// Runtime 会把请求的 TTL 按 Java `int` 解析；普通发布和回复不受这个范围限制。
fn validate_request_ttl(message: &Message) -> Result<()> {
    #[cfg(feature = "cloud_events")]
    use cloudevents::event::ExtensionValue;

    let ttl = match message {
        Message::EventMesh(message) => match message.ttl_millis() {
            None => return Ok(()),
            Some(value) => i32::try_from(value).ok(),
        },
        #[cfg(feature = "cloud_events")]
        Message::CloudEvent(event) => match event.extension(crate::common::ProtocolKey::TTL) {
            None => return Ok(()),
            Some(ExtensionValue::Integer(value)) => i32::try_from(*value).ok(),
            Some(ExtensionValue::String(value)) => value.parse::<i32>().ok(),
            Some(ExtensionValue::Boolean(_)) => None,
        },
    };
    if !matches!(ttl, Some(1..)) {
        return Err(Error::InvalidMessage(format!(
            "gRPC request ttl must be between 1 and {} milliseconds",
            i32::MAX
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
