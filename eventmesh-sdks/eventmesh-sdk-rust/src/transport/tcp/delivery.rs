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

//! 绑定到当前会话的 handler 执行与回复逻辑，供 TCP 各角色共用。

use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;

use super::codec::EncodedFrame;
use super::connection::{DeliveryFailure, InboundPackage, TcpConnection};
use super::frame::Command;
use super::message;
#[cfg(feature = "cloud_events")]
use crate::common::metadata::{classify, WireAttribute};
use crate::error::{Error, Result};
use crate::handler::{check_handler, Handlers};
use crate::message::Message;
use crate::transport::metadata::SEQNUM_FIRST;
use crate::{DeliveryType, NotificationHandler, RequestHandler};

/// TCP 侧还会用请求里的 ID 和 TTL 作为回复的默认值。
/// 在 handler 执行期间，只需保留这些字段、路由元数据以及兜底的 topic。
pub(crate) enum RequestMetadata {
    Native {
        #[cfg(feature = "cloud_events")]
        topic: String,
        attributes: std::collections::HashMap<String, String>,
    },
    #[cfg(feature = "cloud_events")]
    CloudEvent {
        subject: Option<String>,
        extensions: Vec<(String, cloudevents::event::ExtensionValue)>,
    },
}

impl From<&Message> for RequestMetadata {
    fn from(request: &Message) -> Self {
        match request {
            Message::EventMesh(message) => Self::Native {
                #[cfg(feature = "cloud_events")]
                topic: message.topic().to_owned(),
                attributes: native_reply_attributes(message),
            },
            #[cfg(feature = "cloud_events")]
            Message::CloudEvent(event) => {
                use cloudevents::AttributesReader;

                Self::CloudEvent {
                    subject: event.subject().map(str::to_owned),
                    extensions: event
                        .iter_extensions()
                        .filter(|(key, _)| {
                            classify(key) == WireAttribute::ReplyRoute
                                || SEQNUM_FIRST.contains(key)
                                || matches!(*key, "ttl" | "uniqueid")
                        })
                        .map(|(key, value)| (key.to_owned(), value.clone()))
                        .collect(),
                }
            }
        }
    }
}

pub(crate) fn inherit_request_metadata(
    reply: &mut Message,
    request: RequestMetadata,
) -> Result<()> {
    match reply {
        Message::EventMesh(reply) => {
            let mut attributes = match request {
                RequestMetadata::Native { attributes, .. } => attributes,
                #[cfg(feature = "cloud_events")]
                RequestMetadata::CloudEvent { extensions, .. } => extensions
                    .into_iter()
                    .map(|(key, value)| (key, value.to_string()))
                    .collect(),
            };
            crate::transport::metadata::apply_native_fields(reply, &mut attributes, SEQNUM_FIRST)?;
            reply.delivery_context = Some(Box::new(crate::DeliveryContext {
                attributes,
                ..Default::default()
            }));
        }
        #[cfg(feature = "cloud_events")]
        Message::CloudEvent(reply) => {
            use cloudevents::{AttributesReader, AttributesWriter};

            // Java 侧需要先拿到 topic，才能套用 broker 的回复路由。
            // 如果 handler 已经显式设置了 payload 或 subject，就保持原样。
            if reply.subject().is_none() {
                let topic = match &request {
                    RequestMetadata::Native { topic, .. } => Some(topic.as_str()),
                    RequestMetadata::CloudEvent { subject, .. } => subject.as_deref(),
                };
                reply.set_subject(topic);
            }
            // handler 可能会把之前收到的事件直接拿来复用，这里先把旧的路由扩展字段全部清掉，
            // 哪怕当前请求里并没有带这些 key。
            let stale: Vec<_> = reply
                .iter_extensions()
                .filter(|(key, _)| classify(key) == WireAttribute::ReplyRoute)
                .map(|(key, _)| key.to_owned())
                .collect();
            for key in stale {
                reply.remove_extension(&key);
            }
            // 只要回复自己带了业务序列号，无论用的是哪种拼写（seqnum/bizseqno），
            // 都不会再用请求里的另一种拼写去覆盖；TCP 侧本身不会自动生成业务序列号。
            let has_sequence =
                crate::transport::metadata::cloud_event_sequence(reply, SEQNUM_FIRST).is_some();
            let mut inherit = |key: String, value: cloudevents::event::ExtensionValue| {
                let missing = if SEQNUM_FIRST.contains(&key.as_str()) {
                    !has_sequence
                } else {
                    reply.extension(&key).is_none()
                };
                if missing {
                    reply.set_extension(&key, value);
                }
            };
            match request {
                RequestMetadata::Native { attributes, .. } => {
                    for (key, value) in attributes {
                        inherit(key, value.into());
                    }
                }
                RequestMetadata::CloudEvent { extensions, .. } => {
                    for (key, value) in extensions {
                        inherit(key, value);
                    }
                }
            }
        }
    }
    Ok(())
}

fn native_reply_attributes(
    request: &crate::EventMeshMessage,
) -> std::collections::HashMap<String, String> {
    let mut attributes = std::collections::HashMap::new();
    if let Some(ttl) = request.ttl {
        attributes.insert("ttl".into(), ttl.to_string());
    }
    if let Some(sequence) = &request.biz_seq_no {
        attributes.insert("seqnum".into(), sequence.clone());
    }
    if let Some(unique_id) = &request.unique_id {
        attributes.insert("uniqueid".into(), unique_id.clone());
    }
    if let Some(context) = request.delivery_context() {
        attributes.extend(
            context
                .reply_attributes()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
    }
    attributes
}

/// 分发单条服务端推送，并确保回复和 ACK 绝不会发到另一条 socket 上。
/// future 的构造和轮询过程都包在 panic 捕获边界内。
pub(super) async fn dispatch(
    mut delivery: InboundPackage,
    connection: &TcpConnection,
    handlers: &Handlers<impl NotificationHandler, impl RequestHandler>,
    ack: Command,
) -> std::result::Result<(), DeliveryFailure> {
    if !connection.is_generation_active(delivery.generation).await {
        return Ok(());
    }
    let message = message::decode_message(&delivery.package).map_err(DeliveryFailure::Decode)?;
    let kind = if delivery.package.header.cmd == Command::RequestToClient {
        DeliveryType::Sync
    } else {
        DeliveryType::Async
    };
    check_handler(handlers.only(), kind).map_err(DeliveryFailure::Permanent)?;
    // 在等待业务 handler 执行前先释放原始帧数据，避免白占内存。
    let seq = delivery.package.header.seq.take();
    drop(delivery.package);
    let handled = AssertUnwindSafe(async {
        if kind == DeliveryType::Sync {
            let request = RequestMetadata::from(&message);
            let reply = handlers.requests.handle_request(message).await?;
            Ok(Some((reply, request)))
        } else {
            handlers.notifications.notify(message).await.map(|()| None)
        }
    })
    .catch_unwind()
    .await;
    let reply = match handled {
        Ok(result) => result?,
        Err(panic) => {
            let reason = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            return Err(Error::Tcp(format!("TCP handler panicked: {reason}")).into());
        }
    };
    // handler 的执行时间可能超过原 socket 的生命周期；即便正在关闭，
    // 也要如实上报写入失败，而不能把新重连上的会话关掉或把 ACK 错发到新连接。
    if !connection.is_generation_active(delivery.generation).await {
        return Err(Error::ChannelClosed(
            "TCP delivery socket closed while handling message".into(),
        )
        .into());
    }
    // 先校验并编码好 reply 和 ACK 两帧，再往队列里放。
    // 非法回复或超长帧换一条新 socket 也一样编不过，没必要重连。
    let reply = match reply {
        Some((mut reply, request)) => {
            inherit_request_metadata(&mut reply, request).map_err(DeliveryFailure::Permanent)?;
            let frame = message::encode_outbound(
                reply,
                Command::ResponseToServer,
                connection.max_event_size(),
            )
            .and_then(EncodedFrame::new)
            .map_err(DeliveryFailure::Permanent)?;
            Some(frame)
        }
        None => None,
    };
    let ack =
        EncodedFrame::new(message::delivery_ack(ack, seq)).map_err(DeliveryFailure::Permanent)?;
    connection
        .finish_delivery(delivery.generation, reply, ack)
        .await
        .map_err(DeliveryFailure::Processing)
}

#[cfg(all(test, feature = "cloud_events"))]
mod tests;
