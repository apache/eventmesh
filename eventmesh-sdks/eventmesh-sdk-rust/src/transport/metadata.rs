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

//! 入站元数据剥离，以及出站传输层/回复消息的元数据策略。

use std::collections::HashMap;

#[cfg(any(feature = "http-client", feature = "tcp"))]
use crate::common::metadata::{classify, WireAttribute};
use crate::common::metadata::{is_reserved_property, is_sensitive};
use crate::common::ProtocolKey;
use crate::DeliveryContext;

// 查找顺序由各协议编解码器自行决定。这两个字段名表示的是同一个业务序列号，
// 与 TCP 帧序号和去重 ID 相互独立。
#[cfg(any(feature = "grpc", feature = "tcp"))]
pub(super) const SEQNUM_FIRST: [&str; 2] = ["seqnum", "bizseqno"];
#[cfg(feature = "http-client")]
pub(super) const BIZSEQNO_FIRST: [&str; 2] = ["bizseqno", "seqnum"];

/// HTTP 和 gRPC 要求每个业务 ID 都不能为空白；TCP 则允许缺失时不填，
/// 请求关联改由单独的帧序号负责。
#[cfg(any(feature = "grpc", feature = "http-client"))]
pub(super) fn id_or_generate(value: Option<String>) -> String {
    value
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(crate::common::util::generate_business_id)
}

impl DeliveryContext {
    #[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
    pub(crate) fn take_from(attributes: &mut HashMap<String, String>) -> Self {
        let mut context = Self {
            protocol_type: attributes.remove(ProtocolKey::PROTOCOL_TYPE),
            protocol_version: attributes.remove(ProtocolKey::PROTOCOL_VERSION),
            protocol_description: attributes.remove(ProtocolKey::PROTOCOL_DESC),
            attributes: HashMap::new(),
        };
        attributes.retain(|key, value| {
            if is_sensitive(key) {
                false
            } else if is_reserved_property(key) {
                context
                    .attributes
                    .insert(key.clone(), std::mem::take(value));
                false
            } else {
                true
            }
        });
        context
    }

    // 这几个字段名只有在 HTTP Header 中才代表 Runtime 信息；
    // 如果出现在事件体扩展字段里，它们依然属于业务属性。
    #[cfg(feature = "http-client")]
    pub(crate) fn insert_http_header(&mut self, key: &str, value: String) {
        match key {
            "eventmeshcluster" | "eventmeship" | "eventmeshenv" | "eventmeshidc" => {
                self.attributes.entry(key.to_string()).or_insert(value);
            }
            _ => self.insert_missing(key, value),
        }
    }

    #[cfg(any(feature = "http-client", feature = "tcp"))]
    pub(crate) fn insert_missing(&mut self, key: &str, value: String) {
        match key {
            ProtocolKey::PROTOCOL_TYPE => {
                self.protocol_type.get_or_insert(value);
            }
            ProtocolKey::PROTOCOL_VERSION => {
                self.protocol_version.get_or_insert(value);
            }
            ProtocolKey::PROTOCOL_DESC => {
                self.protocol_description.get_or_insert(value);
            }
            _ if !is_sensitive(key) && classify(key) != WireAttribute::Message => {
                self.attributes.entry(key.to_string()).or_insert(value);
            }
            _ => {}
        }
    }

    #[cfg(feature = "tcp")]
    pub(crate) fn reply_attributes(&self) -> impl Iterator<Item = (&String, &String)> {
        self.attributes
            .iter()
            .filter(|(key, _)| classify(key) == WireAttribute::ReplyRoute)
    }

    #[cfg(feature = "tcp")]
    pub(crate) fn into_reply_attributes(self) -> impl Iterator<Item = (String, String)> {
        self.attributes
            .into_iter()
            .filter(|(key, _)| classify(key) == WireAttribute::ReplyRoute)
    }
}

/// 将原生协议上的 wire 属性解码并归位到对应的消息字段。
/// 剩余属性里可能包含存储插件扩展字段，交由调用方自行处理。
pub(crate) fn decode_native_message(
    mut message: crate::EventMeshMessage,
    mut attributes: HashMap<String, String>,
    sequence_keys: [&str; 2],
) -> crate::Result<crate::EventMeshMessage> {
    apply_native_fields(&mut message, &mut attributes, sequence_keys)?;
    message.data_content_type = attributes.remove("datacontenttype");
    // topic 和 content 已经直接取自各协议的权威字段，这里把同名残留属性清掉。
    for key in ["topic", "subject", "content"] {
        attributes.remove(key);
    }
    message.delivery_context = Some(Box::new(crate::DeliveryContext::take_from(&mut attributes)));
    message.props = attributes;
    Ok(message)
}

/// 为入站消息和 TCP 回复提取 ID 与 TTL。显式字段优先级更高；
/// 即使已经有业务序列号，也会把两个序列号别名都消费掉。
pub(super) fn apply_native_fields(
    message: &mut crate::EventMeshMessage,
    attributes: &mut HashMap<String, String>,
    [preferred, alias]: [&str; 2],
) -> crate::Result<()> {
    let ttl = attributes
        .remove(ProtocolKey::TTL)
        .map(|value| {
            value.parse().map_err(|_| {
                crate::Error::InvalidMessage(
                    "wire ttl must be an integer number of milliseconds fitting in i64".into(),
                )
            })
        })
        .transpose()?;
    message.biz_seq_no = [
        message.biz_seq_no.take(),
        attributes.remove(preferred),
        attributes.remove(alias),
    ]
    .into_iter()
    .flatten()
    .find(|value| !value.trim().is_empty());
    let unique_id = attributes.remove("uniqueid");
    message.ttl = message.ttl.or(ttl);
    if message.unique_id.is_none() {
        message.unique_id = unique_id;
    }
    Ok(())
}

/// 优先读取目标协议惯用的字段名。转发过来的事件可能只带了另一种传输协议的写法，
/// 另外纯空白字符串不算有效的业务 ID。
#[cfg(feature = "cloud_events")]
pub(super) fn cloud_event_sequence<'a>(
    event: &'a cloudevents::Event,
    sequence_keys: [&str; 2],
) -> Option<&'a cloudevents::event::ExtensionValue> {
    sequence_keys
        .into_iter()
        .filter_map(|key| event.extension(key))
        .find(|id| !is_blank(id))
}

#[cfg(feature = "cloud_events")]
fn is_blank(value: &cloudevents::event::ExtensionValue) -> bool {
    matches!(value, cloudevents::event::ExtensionValue::String(s) if s.trim().is_empty())
}

// Runtime 也会校验未用到的那个别名。如果只选出非空 ID 而留着空白扩展字段，
// 整次发布依然可能被 Runtime 拒绝。
#[cfg(feature = "cloud_events")]
pub(super) fn is_blank_sequence(key: &str, value: &cloudevents::event::ExtensionValue) -> bool {
    matches!(key, "seqnum" | "bizseqno") && is_blank(value)
}

/// 在把结构化回调中的事件交给业务方之前，先剔除敏感鉴权字段。
#[cfg(all(
    feature = "cloud_events",
    any(feature = "http-client", feature = "tcp")
))]
pub(super) fn sanitize_cloud_event(mut event: cloudevents::Event) -> cloudevents::Event {
    for key in crate::common::metadata::SENSITIVE_KEYS {
        event.remove_extension(key);
    }
    event
}

/// 清理待发送的 CloudEvent，避免把之前客户端的鉴权信息、身份标识或投递路由
/// 带到新的目标传输层上。
#[cfg(all(
    feature = "cloud_events",
    any(feature = "http-client", feature = "tcp")
))]
pub(crate) fn outbound_cloud_event(
    mut event: cloudevents::Event,
    keep_route: impl Fn(&str) -> bool,
) -> crate::Result<cloudevents::Event> {
    // 扩展字段迭代器会借用 event，这里只记录需要删除的 key，
    // 让 payload 和保留下来的字段原地不动。
    let mut discarded = Vec::new();
    for (key, value) in event.iter_extensions() {
        let remove = match classify(key) {
            WireAttribute::Transport | WireAttribute::Delivery => true,
            WireAttribute::ReplyRoute => !keep_route(key),
            WireAttribute::Message => is_blank_sequence(key, value),
        };
        if remove {
            discarded.push(key.to_owned());
        } else {
            super::validation::validate_cloud_event_extension(&event, key)?;
        }
    }
    for key in discarded {
        event.remove_extension(&key);
    }
    Ok(event)
}
