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

//! HTTP 生产者。

#[cfg(feature = "cloud_events")]
use cloudevents::AttributesReader;

use crate::common::status_code::RequestCode;
use crate::config::validate_group;
use crate::error::Result;
use crate::message::{Message, PublishReceipt};
use crate::model::EventMeshProtocolType;
use crate::transport::http::client::HttpClient;
use crate::transport::http::codec;

/// 通过 [`HttpClient::producer`] 创建的 HTTP 消息发布能力。
pub struct HttpProducer {
    client: HttpClient,
    group: String,
}

impl HttpProducer {
    pub(crate) fn new(client: HttpClient, group: String) -> Result<Self> {
        validate_group("producer", &group)?;
        Ok(Self { client, group })
    }

    /// 发布一条原生 EventMesh 消息或 CloudEvent，并等待 Runtime 接收确认。
    ///
    /// 如果 HTTP 响应头中的 `code` 与当前请求命令冲突，将返回 [`crate::Error::Protocol`]。
    /// 由于该响应头只标识命令类型，无法区分两次不同的发布请求，在可能返回重复响应的部署环境中，
    /// 请通过 [`HttpConfig::with_publish_connection_reuse`](crate::config::HttpConfig::with_publish_connection_reuse)
    /// 关闭连接复用。
    ///
    /// 收到 `Error::Server { code: 15, .. }` 时，消息是否投递成功是不确定的——Java Runtime
    /// 可能在返回该错误 10 秒后重新向 Broker 发送。如需去重，请在首次发布前自行设置
    /// `biz_seq_no` 和 `unique_id`（CloudEvents 对应 `bizseqno` 和 `uniqueid` 扩展属性），
    /// 并在重试时复用它们；未提供时 SDK 会在每次调用时自动生成新 ID。
    ///
    /// 发布 CloudEvents 时，事件自身的 `specversion` 会作为 `protocolversion` 请求头发送，
    /// 而 EventMesh HTTP 命令的 `version` 保持为 1.0。缺失或空白的 `bizseqno` 会回退到
    /// gRPC 的 `seqnum`。超出有符号 32 位整数范围的扩展属性整数应编码为十进制字符串。
    /// 标记为 JSON 的文本和字节内容必须是合法的完整 JSON 文档；若要发送纯 JSON 字符串字面量，
    /// 请使用 `serde_json::json!("hello")`。
    ///
    /// 通过 HTTP 发布二进制 CloudEvent 数据前，请务必设置媒体类型，例如普通字节流使用
    /// `.data("application/octet-stream", bytes)`。SDK 不会自动补填缺失的媒体类型，
    /// 而 Runtime 1.12 可能会把未标注类型的字节当成 JSON 解析，导致数据被篡改或生成非法的
    /// Webhook 请求体。
    ///
    /// Runtime 会将业务属性映射为 CloudEvents 扩展属性，因此属性名只能包含小写 ASCII 字母
    /// 和数字；不合法的名称会在发往 Runtime 之前直接返回 [`crate::Error::InvalidMessage`]。
    /// HTTP 线协议允许保留空的原生消息体，但 RocketMQ 存储层会拒绝空消息体。
    pub async fn publish(&self, message: impl Into<Message>) -> Result<PublishReceipt> {
        let config = self.client.config();
        let headers_for = |protocol_type, version: &str| {
            codec::build_headers(
                RequestCode::MSG_SEND_ASYNC,
                protocol_type,
                version,
                config.identity(),
                config.credentials(),
            )
        };
        let (body, headers) = match message.into() {
            Message::EventMesh(message) => {
                crate::transport::validation::validate_native_publish(&message)?;
                for key in message.properties().keys() {
                    crate::transport::validate_extension_name(key)?;
                }
                (
                    codec::encode_publish(message, &self.group)?,
                    headers_for(
                        EventMeshProtocolType::EventMeshMessage,
                        codec::NATIVE_PROTOCOL_VERSION,
                    ),
                )
            }
            #[cfg(feature = "cloud_events")]
            Message::CloudEvent(event) => {
                let headers = headers_for(
                    EventMeshProtocolType::CloudEvents,
                    event.specversion().as_str(),
                );
                (codec::encode_cloud_event(event, &self.group)?, headers)
            }
        };
        let text = self.client.post_publish(&body, &headers).await?;
        let response = codec::parse_response(&text)?;
        PublishReceipt::from_response(response, "publish failed")
    }
}
