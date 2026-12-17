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

//! Session-bound handler execution and replies shared by TCP roles.

use std::panic::AssertUnwindSafe;

use futures_util::FutureExt;

use super::codec::EncodedFrame;
use super::connection::{DeliveryFailure, InboundPackage, TcpConnection};
use super::frame::Command;
use super::message;
use crate::error::{Error, Result};
use crate::handler::{check_handler, Handlers};
use crate::message::Message;
use crate::transport::metadata::SEQNUM_FIRST;
use crate::{DeliveryType, NotificationHandler, RequestHandler};

/// Retain the request route while the handler owns the message. The payload
/// can be several MiB and is never needed to construct a reply.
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
    use crate::common::metadata::is_reserved_property;
    #[cfg(feature = "cloud_events")]
    use crate::common::metadata::{classify, WireAttribute};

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
            reply.delivery_context =
                Some(Box::new(crate::DeliveryContext::take_from(&mut attributes)));
            for (key, value) in attributes {
                if !is_reserved_property(&key) {
                    reply.props.entry(key).or_insert(value);
                }
            }
        }
        #[cfg(feature = "cloud_events")]
        Message::CloudEvent(reply) => {
            use crate::transport::validation::is_cloud_event_field;
            use cloudevents::{AttributesReader, AttributesWriter};

            // Java needs a topic before it can apply the broker reply route.
            // Leave the handler's payload and explicit subject untouched.
            if reply.subject().is_none() {
                let topic = match &request {
                    RequestMetadata::Native { topic, .. } => Some(topic.as_str()),
                    RequestMetadata::CloudEvent { subject, .. } => subject.as_deref(),
                };
                reply.set_subject(topic);
            }
            // A handler may return a previously received event. Remove all
            // foreign delivery routing, including keys absent on this request.
            let stale: Vec<_> = reply
                .iter_extensions()
                .filter(|(key, _)| classify(key) != WireAttribute::Other)
                .map(|(key, _)| key.to_owned())
                .collect();
            for key in stale {
                reply.remove_extension(&key);
            }
            // A reply sequence owns both spellings, even when the request
            // uses the other one. TCP does not generate a business sequence.
            let has_sequence =
                crate::transport::metadata::cloud_event_sequence(reply, SEQNUM_FIRST).is_some();
            let mut inherit = |key: String, value: cloudevents::event::ExtensionValue| {
                if is_cloud_event_field(reply, &key) {
                    return;
                }
                match classify(&key) {
                    WireAttribute::Transport | WireAttribute::Storage => {}
                    WireAttribute::Other if SEQNUM_FIRST.contains(&key.as_str()) => {
                        if !has_sequence {
                            reply.set_extension(&key, value);
                        }
                    }
                    WireAttribute::Other if reply.extension(&key).is_some() => {}
                    _ => reply.set_extension(&key, value),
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
    let mut attributes = request.props.clone();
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

/// Dispatch one delivery without acknowledging or replying on another socket.
/// Both future construction and polling are covered by the unwind boundary.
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
    // Release the raw payload before waiting on the application.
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
    // A handler may outlive its socket. Report the failed write even during
    // shutdown, without closing a replacement session or sending on it.
    if !connection.is_generation_active(delivery.generation).await {
        return Err(Error::ChannelClosed(
            "TCP delivery socket closed while handling message".into(),
        )
        .into());
    }
    // Validate and encode both frames before queueing either. A new socket
    // cannot fix an invalid reply or a frame exceeding the protocol limit.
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
mod tests {
    use super::*;
    use cloudevents::{AttributesReader, Data, EventBuilder, EventBuilderV10};

    #[test]
    fn cloud_event_reply_inherits_only_a_missing_subject_from_either_request_kind() {
        let event = EventBuilderV10::new()
            .id("reply")
            .source("urn:test")
            .ty("response")
            .extension("msgtype", "foreign")
            .data(
                "application/cloudevents+json",
                serde_json::json!({"result": "ok"}),
            )
            .build()
            .unwrap();
        let request = EventBuilderV10::new()
            .id("request")
            .source("urn:test")
            .ty("request")
            .subject("orders")
            .data("application/cloudevents+json", "request")
            .build()
            .unwrap();
        for original in [
            Message::EventMesh(crate::EventMeshMessage::new("orders", "request").unwrap()),
            Message::CloudEvent(request),
        ] {
            let mut reply = Message::CloudEvent(event.clone());
            inherit_request_metadata(&mut reply, (&original).into()).unwrap();
            let wire = message::encode_outbound(reply, Command::ResponseToServer, None).unwrap();
            let decoded = message::parse_cloud_event(&wire.body).unwrap();
            assert_eq!(decoded.subject(), Some("orders"));
            assert_eq!(decoded.data(), event.data());
            assert!(decoded.extension("msgtype").is_none());
        }
    }

    #[test]
    fn native_request_keeps_cloud_event_reply_data_and_replaces_foreign_route() {
        let request = message::parse_message(&super::super::frame::PackageBody::Text(
            serde_json::json!({
                "topic": "requests", "body": "request",
                "properties": {"ttl": "5000", "cluster": "current", "custom": "request",
                    "seqnum": "request-seq", "msgtype": "persistent",
                    "data": "original request property", "data_base64": "conflict"}
            })
            .to_string(),
        ))
        .unwrap();
        let event = EventBuilderV10::new()
            .id("reply-id")
            .source("urn:reply")
            .ty("reply")
            .subject("replies")
            .data("application/cloudevents+json", vec![0, 255, 128])
            .extension("cluster", "foreign")
            .extension("msgtype", "foreign")
            .extension("bizseqno", "reply-seq")
            .extension("req0group", "foreign-only")
            .extension("custom", "reply")
            .build()
            .unwrap();
        let mut reply = Message::CloudEvent(event.clone());

        inherit_request_metadata(&mut reply, (&Message::EventMesh(request)).into()).unwrap();
        let Message::CloudEvent(reply) = reply else {
            panic!("reply dialect changed")
        };
        assert_eq!(reply.data(), event.data());
        assert!(reply.extension("data").is_none());
        assert!(reply.extension("data_base64").is_none());
        assert!(matches!(reply.data(), Some(Data::Binary(bytes)) if bytes == &[0, 255, 128]));
        assert_eq!(reply.id(), event.id());
        assert_eq!(reply.source(), event.source());
        assert_eq!(reply.datacontenttype(), event.datacontenttype());
        assert_eq!(reply.extension("cluster").unwrap().to_string(), "current");
        assert_eq!(
            reply.extension("msgtype").unwrap().to_string(),
            "persistent"
        );
        assert_eq!(
            reply.extension("bizseqno").unwrap().to_string(),
            "reply-seq"
        );
        assert!(reply.extension("seqnum").is_none());
        assert!(reply.extension("req0group").is_none());
        assert_eq!(reply.extension("custom").unwrap().to_string(), "reply");
        assert_eq!(reply.extension("ttl").unwrap().to_string(), "5000");
    }

    #[test]
    fn cloud_event_request_only_supplies_metadata_to_native_reply() {
        let request = EventBuilderV10::new()
            .id("request-id")
            .source("urn:request")
            .ty("request")
            // No subject or payload is needed to inherit routing metadata.
            .extension("cluster", "current")
            .extension("ttl", 5000)
            .extension("seqnum", "sequence")
            .extension("bizseqno", "conflicting-alias")
            .extension("msgtype", "persistent")
            .extension("custom", "request")
            .build()
            .unwrap();
        let native = crate::EventMeshMessage::new("replies", "reply payload")
            .unwrap()
            .with_data_content_type("text/plain")
            .with_property("custom", "reply")
            .unwrap()
            .with_property("msgtype", "foreign")
            .unwrap();
        let mut reply = Message::EventMesh(native);

        inherit_request_metadata(&mut reply, (&Message::CloudEvent(request)).into()).unwrap();
        let wire = message::encode_outbound(reply, Command::ResponseToServer, None).unwrap();
        let reply = message::parse_message(&wire.body).unwrap();
        assert_eq!(
            reply.delivery_context().unwrap().attribute("msgtype"),
            Some("persistent")
        );
        assert_eq!(reply.content(), "reply payload");
        assert_eq!(reply.data_content_type(), Some("text/plain"));
        assert_eq!(reply.ttl_millis(), Some(5000));
        assert_eq!(reply.biz_seq_no(), Some("sequence"));
        assert_eq!(reply.get_prop("custom"), Some("reply"));
        assert_eq!(
            reply.delivery_context().unwrap().attribute("cluster"),
            Some("current")
        );
    }
}
