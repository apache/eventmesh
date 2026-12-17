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

use crate::transport::{
    grpc::{codec, consumer::build_reply},
    tcp::{
        codec::TcpCodec,
        frame::{Command, Header, Package, PackageBody},
    },
};
use crate::{
    config::{Endpoint, GrpcConfig, ReconnectPolicy, TcpConfig},
    DeliveryType, Message, NotificationHandler, RequestHandler, Result, Subscription, TcpClient,
};
use cloudevents::{EventBuilder, EventBuilderV10};
use futures_util::{SinkExt, StreamExt};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Notify, Semaphore},
};
use tokio_util::codec::Framed;

fn native_header(command: Command, sequence: impl Into<String>) -> Header {
    let mut header = Header::new(command, sequence);
    header
        .properties
        .insert("protocoltype".into(), "eventmeshmessage".into());
    header
}

fn config() -> GrpcConfig {
    GrpcConfig::new(Endpoint::new("127.0.0.1", 10205).unwrap())
}

fn text_event(id: &str) -> cloudevents::Event {
    EventBuilderV10::new()
        .id(id)
        .source("urn:test")
        .ty("test")
        .subject("orders")
        .data("text/plain", "pong")
        .build()
        .unwrap()
}

fn structured_event(data: impl Into<cloudevents::Data>) -> cloudevents::Event {
    EventBuilderV10::new()
        .id("order")
        .source("urn:test")
        .ty("order.created")
        .subject("orders")
        .data("application/cloudevents+json", data)
        .build()
        .unwrap()
}

fn http_event(event: &cloudevents::Event) -> Result<cloudevents::Event> {
    let fields = super::http::codec::encode_cloud_event(event.clone(), "group")?;
    let (_, body) = fields.iter().find(|(key, _)| key == "content").unwrap();
    Ok(serde_json::from_str(body)?)
}

#[test]
fn cloud_event_sequence_uses_destination_then_alias_without_regenerating_ids() {
    for (seq, biz, grpc_expected, http_expected) in [
        ("order-1", " ", "order-1", "order-1"),
        ("", "order-2", "order-2", "order-2"),
        ("order-3", "order-4", "order-3", "order-4"),
    ] {
        let mut event = text_event("event");
        event.set_extension("seqnum", seq);
        event.set_extension("bizseqno", biz);
        event.set_extension("uniqueid", "stable");
        let grpc = codec::from_cloudevent(event.clone(), &config(), "group").unwrap();
        let http = http_event(&event).unwrap();
        assert_eq!(codec::get_seq_num(&grpc), grpc_expected);
        assert_eq!(
            grpc.attributes
                .get("bizseqno")
                .map(crate::proto_gen::attr_as_str)
                .as_deref(),
            (!biz.trim().is_empty()).then_some(biz)
        );
        assert_eq!(codec::get_unique_id(&grpc), "stable");
        assert_eq!(
            http.extension("bizseqno").unwrap().to_string(),
            http_expected
        );
        assert_eq!(http.extension("uniqueid").unwrap().to_string(), "stable");
        assert_eq!(
            http.extension("seqnum").map(ToString::to_string).as_deref(),
            (!seq.trim().is_empty()).then_some(seq)
        );
        assert_eq!(event.extension("seqnum").unwrap().to_string(), seq);
        assert_eq!(event.extension("bizseqno").unwrap().to_string(), biz);
    }
}

#[test]
fn tcp_msgtype_survives_new_sends_only_on_tcp() {
    use super::tcp::message::{build_cloud_event_package, parse_cloud_event};
    let mut event = structured_event(serde_json::json!({"id": 42}));
    event.set_extension("msgtype", "persistent");
    event.set_extension("msg99type", "old-route");
    event.set_extension("cluster", "old-cluster");
    for command in [
        Command::AsyncMessageToServer,
        Command::BroadcastMessageToServer,
        Command::RequestToServer,
    ] {
        let package = build_cloud_event_package(&event, command).unwrap();
        let sent = parse_cloud_event(&package.body).unwrap();
        assert_eq!(sent.extension("msgtype").unwrap().to_string(), "persistent");
        assert_eq!(sent.extension("msg99type"), event.extension("msg99type"));
        assert!(sent.extension("cluster").is_none());
    }
    assert!(http_event(&event).unwrap().extension("msgtype").is_none());
    let grpc = codec::from_cloudevent(event.clone(), &config(), "group").unwrap();
    assert!(!grpc.attributes.contains_key("msgtype"));
    assert_eq!(
        event.extension("cluster").unwrap().to_string(),
        "old-cluster"
    );
}

#[test]
fn structured_encoders_validate_integer_extensions_after_ttl_conversion() {
    use super::tcp::message::build_cloud_event_package;
    let mut event = structured_event(serde_json::json!({"id": 42}));
    for value in [i64::from(i32::MIN), i64::from(i32::MAX)] {
        event.set_extension("businessid", value);
        assert_eq!(
            http_event(&event).unwrap().extension("businessid"),
            event.extension("businessid")
        );
        build_cloud_event_package(&event, Command::ResponseToServer).unwrap();
    }
    for value in [i64::from(i32::MIN) - 1, i64::from(i32::MAX) + 1] {
        event.set_extension("businessid", value);
        assert!(
            matches!(http_event(&event), Err(crate::Error::InvalidMessage(e)) if e.contains("businessid"))
        );
        for cmd in [
            Command::RequestToServer,
            Command::AsyncMessageToServer,
            Command::BroadcastMessageToServer,
            Command::ResponseToServer,
        ] {
            assert!(
                matches!(build_cloud_event_package(&event, cmd), Err(crate::Error::InvalidMessage(e)) if e.contains("businessid"))
            );
        }
    }
    event.remove_extension("businessid");
    event.set_extension("bizseqno", i64::MAX);
    assert!(matches!(
        http_event(&event),
        Err(crate::Error::InvalidMessage(_))
    ));
    event.remove_extension("bizseqno");
    event.set_extension("ttl", i64::MAX);
    build_cloud_event_package(&event, Command::RequestToServer).unwrap();
    assert!(build_cloud_event_package(&event, Command::ResponseToServer).is_err());
}

#[test]
fn json_documents_keep_their_shape_across_all_transports() {
    use super::tcp::message::{build_cloud_event_package, parse_cloud_event};
    use cloudevents::Data;
    for input in [
        Data::String(r#"{"id":42}"#.into()),
        Data::Binary(br#"{"id":42}"#.to_vec()),
        Data::Json(serde_json::json!("literal")),
    ] {
        let event = structured_event(input);
        let grpc = codec::to_cloudevent(
            codec::from_cloudevent(event.clone(), &config(), "group").unwrap(),
            false,
        )
        .unwrap();
        let tcp = build_cloud_event_package(&event, Command::RequestToServer).unwrap();
        assert_eq!(parse_cloud_event(&tcp.body).unwrap().data(), grpc.data());
        assert_eq!(http_event(&event).unwrap().data(), grpc.data());
    }
}

#[test]
fn json_integer_boundaries_and_quoted_ids_survive_forwarding() {
    use super::tcp::message::{build_cloud_event_package, parse_cloud_event};
    let expected = serde_json::json!({
        "min": i64::MIN,
        "max": u64::MAX,
        "id": "18446744073709551617"
    });
    let event = structured_event(expected.to_string());
    let grpc = codec::to_cloudevent(
        codec::from_cloudevent(event.clone(), &config(), "group").unwrap(),
        false,
    )
    .unwrap();
    let tcp = build_cloud_event_package(&event, Command::RequestToServer).unwrap();
    for decoded in [
        grpc,
        parse_cloud_event(&tcp.body).unwrap(),
        http_event(&event).unwrap(),
    ] {
        let Some(cloudevents::Data::Json(value)) = decoded.data() else {
            panic!("expected a JSON object")
        };
        assert_eq!(value, &expected);
    }
}

#[test]
fn tcp_rejects_non_json_binary_before_publish_or_reply() {
    let event = structured_event(b"hello".to_vec());
    for cmd in [
        Command::RequestToServer,
        Command::AsyncMessageToServer,
        Command::BroadcastMessageToServer,
        Command::ResponseToServer,
    ] {
        assert!(matches!(
            super::tcp::message::build_cloud_event_package(&event, cmd),
            Err(crate::Error::InvalidMessage(_))
        ));
    }
}

#[test]
fn grpc_untyped_binary_roundtrips_including_as_a_reply() {
    use cloudevents::{AttributesReader, AttributesWriter};
    let mut event = structured_event(vec![255, 0]);
    event.set_datacontenttype(None::<String>);
    let wire = codec::from_cloudevent(event.clone(), &config(), "group").unwrap();
    assert!(!wire.attributes.contains_key("datacontenttype"));
    let request = codec::from_cloudevent(text_event("request"), &config(), "group").unwrap();
    let reply = build_reply(
        Message::CloudEvent(event.clone()),
        (&request).into(),
        &config(),
        "group",
    )
    .unwrap();
    for wire in [wire, reply] {
        let decoded = codec::to_cloudevent(wire, false).unwrap();
        assert_eq!(decoded.datacontenttype(), None);
        assert_eq!(decoded.data(), event.data());
    }
}

#[test]
fn debug_omits_delivery_secrets_and_payloads() {
    let mut event = text_event("example");
    event.set_extension("passwd", "old-secret");
    let push =
        super::http::codec::parse_push_body("topic=orders&content=old-secret&extFields=old-secret")
            .unwrap();
    for formatted in [format!("{push:?}"), format!("{:?}", Message::from(event))] {
        assert!(!formatted.contains("old-secret"));
    }
}

#[test]
fn text_cloud_event_reply_preserves_decodable_content_type() {
    let event = text_event("reply");
    let request = codec::from_cloudevent(event.clone(), &config(), "group").unwrap();
    let wire = build_reply(
        Message::CloudEvent(event),
        (&request).into(),
        &config(),
        "reply-group",
    )
    .unwrap();
    let result = codec::to_cloudevent(wire, false);
    assert!(
        result.is_ok(),
        "text/plain reply became undecodable: {result:?}"
    );
}

#[test]
fn native_replies_do_not_restore_removed_properties() {
    use super::tcp::{delivery::inherit_request_metadata, message};
    use crate::EventMeshMessage;

    let request = EventMeshMessage::new("orders", "ping")
        .unwrap()
        .with_property("tenant", "alpha")
        .unwrap()
        .with_property("requestid", "keep")
        .unwrap();
    let grpc = codec::from_event_mesh_message(request.clone(), &config(), "group").unwrap();
    let mut edited = request.clone();
    assert_eq!(edited.remove_prop("tenant").as_deref(), Some("alpha"));
    let grpc_reply =
        build_reply(edited.clone().into(), (&grpc).into(), &config(), "group").unwrap();
    let mut tcp_reply = Message::from(edited);
    inherit_request_metadata(&mut tcp_reply, (&Message::from(request)).into()).unwrap();
    let tcp = message::build_message_package(
        tcp_reply.into_event_mesh().unwrap(),
        Command::ResponseToServer,
    )
    .unwrap();
    for reply in [
        codec::to_event_mesh_message(grpc_reply).unwrap(),
        message::parse_message(&tcp.body).unwrap(),
    ] {
        assert_eq!(reply.get_prop("tenant"), None);
        assert_eq!(reply.get_prop("requestid"), Some("keep"));
    }
}

#[test]
fn grpc_reply_keeps_json_and_binary_payloads_and_business_attributes() {
    use cloudevents::{AttributesReader, Data};
    for (content_type, data) in [
        (
            "application/json",
            Data::Json(serde_json::json!({"reply": true})),
        ),
        ("application/octet-stream", Data::Binary(vec![0, 128, 255])),
    ] {
        let mut reply = EventBuilderV10::new()
            .id("reply-id")
            .source("urn:reply")
            .ty("reply-type")
            .subject("orders")
            .data(content_type, data.clone())
            .build()
            .unwrap();
        reply.set_extension("tenant", "reply-tenant");
        let mut request =
            codec::from_cloudevent(text_event("request"), &config(), "group").unwrap();
        request.attributes.insert(
            "tenant".into(),
            crate::proto_gen::attr_str("request-tenant"),
        );
        request.attributes.insert(
            "requestid".into(),
            crate::proto_gen::attr_str("business-id"),
        );
        request.attributes.insert(
            "data".into(),
            crate::proto_gen::attr_str("request property"),
        );
        let wire = build_reply(
            Message::CloudEvent(reply),
            (&request).into(),
            &config(),
            "reply-group",
        )
        .unwrap();
        let decoded = codec::to_cloudevent(wire, false).unwrap();
        assert_eq!(decoded.id(), "reply-id");
        assert_eq!(decoded.source().to_string(), "urn:reply");
        assert_eq!(decoded.ty(), "reply-type");
        assert_eq!(decoded.datacontenttype(), Some(content_type));
        assert_eq!(decoded.data(), Some(&data));
        assert!(decoded.extension("data").is_none());
        assert_eq!(
            decoded.extension("tenant").unwrap().to_string(),
            "reply-tenant"
        );
        assert!(decoded.extension("requestid").is_none());
    }
}

#[test]
fn tcp_cloud_event_reply_overrides_only_current_delivery_route() {
    use crate::transport::tcp::{delivery::inherit_request_metadata, message};
    use cloudevents::AttributesReader;
    let mut current = text_event("request");
    current.set_extension("correlation99id", "current-request");
    current.set_extension("reply99to99client", "current-client");
    current.set_extension("queueoffset", "42");
    current.set_extension("uniq99key", "request-id");
    current.set_extension("delay", "2");
    current.set_extension("tenant", "request-tenant");
    current.set_extension("requestid", "request-only");
    current.set_extension("submessagetype", "subscription_reply");
    current.set_extension("msg99type", "old");
    current.set_extension("statuscode", "202");
    let reply = EventBuilderV10::new()
        .id("reply")
        .source("urn:reply")
        .ty("reply-type")
        .subject("orders")
        .data(
            "application/cloudevents+json",
            serde_json::json!({"ok":true}),
        )
        .extension("correlation99id", "foreign-request")
        .extension("reply99to99client", "foreign-client")
        .extension("queueid", "old")
        .extension("uniq99key", "foreign-id")
        .extension("tran99msg", "true")
        .extension("username", "foreign-user")
        .extension("tenant", "reply-tenant")
        .build()
        .unwrap();
    let mut reply = Message::CloudEvent(reply);
    inherit_request_metadata(&mut reply, (&Message::CloudEvent(current)).into()).unwrap();
    let Message::CloudEvent(event) = reply else {
        unreachable!()
    };
    let wire = message::build_cloud_event_package(&event, Command::ResponseToServer).unwrap();
    let decoded = message::parse_cloud_event(&wire.body).unwrap();
    assert_eq!(decoded.id(), "reply");
    assert_eq!(
        decoded.extension("tenant").unwrap().to_string(),
        "reply-tenant"
    );
    assert_eq!(
        decoded.extension("correlation99id").unwrap().to_string(),
        "current-request"
    );
    assert_eq!(
        decoded.extension("reply99to99client").unwrap().to_string(),
        "current-client"
    );
    assert!(decoded.extension("username").is_none());
    assert!(decoded.extension("requestid").is_none());
    assert!(decoded.extension("submessagetype").is_none());
    assert!(decoded.extension("msg99type").is_none());
    assert!(decoded.extension("statuscode").is_none());
    assert!(decoded.extension("queueid").is_none());
    assert!(decoded.extension("queueoffset").is_none());
    assert_eq!(
        decoded.extension("uniq99key").unwrap().to_string(),
        "foreign-id"
    );
    assert!(decoded.extension("delay").is_none());
    assert_eq!(decoded.extension("tran99msg").unwrap().to_string(), "true");
}

#[test]
fn cloud_event_extensions_cannot_shadow_envelope_fields() {
    use crate::transport::{http, tcp};
    use cloudevents::AttributesReader;

    let mut event = EventBuilderV10::new()
        .id("stable")
        .source("urn:test")
        .ty("order")
        .subject("orders")
        .data("application/cloudevents+json", serde_json::json!({"id":42}))
        .build()
        .unwrap();
    for key in [
        "subject",
        "data",
        "data_base64",
        "id",
        "source",
        "type",
        "specversion",
        "dataschema",
        "datacontenttype",
        "time",
    ] {
        event.set_extension(key, "changed");
        for err in [
            http::codec::encode_cloud_event(event.clone(), "group").unwrap_err(),
            tcp::message::build_cloud_event_package(&event, Command::RequestToServer).unwrap_err(),
            codec::from_cloudevent(event.clone(), &config(), "group").unwrap_err(),
        ] {
            assert!(
                matches!(err, crate::Error::InvalidMessage(ref reason) if reason.contains(key)),
                "{key}: {err}"
            );
        }
        assert_eq!(event.subject(), Some("orders"));
        event.remove_extension(key);
    }
    let mut legacy = cloudevents::EventBuilderV03::from(event).build().unwrap();
    for key in ["schemaurl", "datacontentencoding"] {
        legacy.set_extension(key, "changed");
        assert!(matches!(
            http::codec::encode_cloud_event(legacy.clone(), "group"),
            Err(crate::Error::InvalidMessage(reason)) if reason.contains(key)
        ));
        legacy.remove_extension(key);
    }
}

#[test]
fn new_cloud_event_operation_filters_reserved_metadata_without_mutating_input() {
    use crate::transport::tcp::message;
    use cloudevents::AttributesReader;
    let event = EventBuilderV10::new()
        .id("original")
        .source("urn:test")
        .ty("business-type")
        .subject("orders")
        .data(
            "application/cloudevents+json",
            serde_json::json!({"ok":true}),
        )
        .extension("token", "old-secret")
        .extension("username", "old-user")
        .extension("sys", "old-client")
        .extension("correlation99id", "old-route")
        .extension("queueoffset", "42")
        .extension("messageid", "broker-id")
        .extension("timeout", "2147483648")
        .extension("uniq99key", "rocketmq-client-id")
        .extension("delay", "2")
        .extension("tran99msg", "true")
        .extension("retry99topic", "old-topic")
        .extension("wait", "500")
        .extension("waitms", "500")
        .extension("reconsume99time", "3")
        .extension("store99time", "100")
        .extension("leave99time", "400")
        .extension("origin99message99id", "old-message")
        .extension("eventmeshsendbacktimes", "2")
        .extension("keys", "business-keys")
        .extension("tags", "business-tags")
        .extension("uniq99key2", "custom")
        .extension("tenant", "store-a")
        .extension("url", "https://example.org/orders")
        .extension("clienttype", "mobile")
        .extension("consumergroup", "customers")
        .extension("requestid", "business-request")
        .build()
        .unwrap();
    let grpc = codec::to_cloudevent(
        codec::from_cloudevent(event.clone(), &config(), "group").unwrap(),
        false,
    )
    .unwrap();
    let tcp = message::parse_cloud_event(
        &message::build_cloud_event_package(&event, Command::RequestToServer)
            .unwrap()
            .body,
    )
    .unwrap();
    let http = http_event(&event).unwrap();
    for outbound in [grpc, tcp, http] {
        assert_eq!(outbound.id(), event.id());
        assert_eq!(outbound.data(), event.data());
        assert_eq!(outbound.extension("tenant").unwrap().to_string(), "store-a");
        assert_eq!(
            outbound.extension("requestid").unwrap().to_string(),
            "business-request"
        );
        assert!(outbound.extension("token").is_none());
        assert!(outbound.extension("correlation99id").is_none());
        assert!(outbound.extension("queueoffset").is_none());
        assert!(outbound.extension("messageid").is_none());
        assert!(outbound.extension("timeout").is_none());
        for key in ["store99time", "leave99time", "eventmeshsendbacktimes"] {
            assert!(outbound.extension(key).is_none(), "{key}");
        }
        for key in [
            "uniq99key",
            "delay",
            "tran99msg",
            "wait",
            "retry99topic",
            "reconsume99time",
            "origin99message99id",
            "keys",
            "tags",
            "uniq99key2",
            "waitms",
            "url",
            "clienttype",
            "consumergroup",
        ] {
            assert_eq!(outbound.extension(key), event.extension(key));
        }
        assert_ne!(
            outbound
                .extension("username")
                .map(ToString::to_string)
                .as_deref(),
            Some("old-user")
        );
        assert_ne!(
            outbound
                .extension("sys")
                .map(ToString::to_string)
                .as_deref(),
            Some("old-client")
        );
    }
    assert_eq!(event.extension("token").unwrap().to_string(), "old-secret");
    assert_eq!(event.extension("queueoffset").unwrap().to_string(), "42");
    assert_eq!(
        event.extension("uniq99key").unwrap().to_string(),
        "rocketmq-client-id"
    );
    assert_eq!(
        event.extension("correlation99id").unwrap().to_string(),
        "old-route"
    );
}

#[test]
fn received_cloud_events_hide_sender_credentials_before_forwarding() {
    let mut event = text_event("source");
    event.set_extension("token", "source-token");
    event.set_extension("passwd", "source-password");
    let body = PackageBody::Text(serde_json::to_string(&event).unwrap());
    let tcp = super::tcp::message::parse_cloud_event(&body).unwrap();
    let mut wire = codec::from_cloudevent(event, &config(), "source").unwrap();
    assert!(!wire.attributes.contains_key("token"));
    wire.attributes
        .insert("token".into(), crate::proto_gen::attr_str("source-token"));
    let received = codec::to_cloudevent(wire, false).unwrap();
    for key in ["token", "passwd"] {
        assert!(received.extension(key).is_none());
        assert!(tcp.extension(key).is_none());
    }
    let forwarded = codec::from_cloudevent(received, &config(), "destination").unwrap();
    assert!(
        !forwarded.attributes.contains_key("token"),
        "source token leaked into destination request"
    );
}

#[test]
fn cloud_event_reply_uses_current_request_routing() {
    let mut request = codec::from_cloudevent(text_event("request"), &config(), "group").unwrap();
    request.attributes.insert(
        "correlation99id".into(),
        crate::proto_gen::attr_str("current-request"),
    );
    let mut reply = text_event("foreign-reply");
    request
        .attributes
        .insert("queueid".into(), crate::proto_gen::attr_str("3"));
    reply.set_extension("queueoffset", "old");
    reply.set_extension("origin99message99id", "old-id");
    reply.set_extension("delay", "2");
    request
        .attributes
        .insert("tran99msg".into(), crate::proto_gen::attr_str("true"));
    request.attributes.insert(
        "retry99topic".into(),
        crate::proto_gen::attr_str("old-topic"),
    );
    reply.set_extension("correlation99id", "foreign-request");
    let result = build_reply(
        Message::CloudEvent(reply),
        (&request).into(),
        &config(),
        "reply-group",
    )
    .unwrap();
    assert!(!result.attributes.contains_key("queueid"));
    assert!(!result.attributes.contains_key("queueoffset"));
    assert_eq!(
        crate::proto_gen::attr_as_str(&result.attributes["origin99message99id"]),
        "old-id"
    );
    assert!(!result.attributes.contains_key("retry99topic"));
    assert!(!result.attributes.contains_key("tran99msg"));
    assert_eq!(
        crate::proto_gen::attr_as_str(&result.attributes["delay"]),
        "2"
    );
    assert_eq!(
        crate::proto_gen::attr_as_str(&result.attributes["correlation99id"]),
        "current-request"
    );
}

struct SlowHandler {
    entered: Arc<Notify>,
    release: Arc<Semaphore>,
}

impl NotificationHandler for SlowHandler {
    async fn notify(&self, _: Message) -> Result<()> {
        self.entered.notify_one();
        self.release.acquire().await.unwrap().forget();
        Ok(())
    }
}

impl RequestHandler for SlowHandler {
    async fn handle_request(&self, request: Message) -> Result<Message> {
        self.notify(request).await?;
        Ok(crate::EventMeshMessage::new("orders", "reply")?.into())
    }
}

fn response(command: Command, request: &Package) -> Package {
    Package::new(Header::new(
        command,
        request.header.seq.clone().unwrap_or_default(),
    ))
}

#[tokio::test]
async fn tcp_inflight_delivery_does_not_ack_on_new_session() {
    late_delivery_keeps_its_session(Command::AsyncMessageToClient).await;
}

#[tokio::test]
async fn tcp_inflight_request_does_not_reply_on_new_session() {
    late_delivery_keeps_its_session(Command::RequestToClient).await;
}

async fn late_delivery_keeps_its_session(command: Command) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let handler = SlowHandler {
        entered: entered.clone(),
        release: release.clone(),
    };
    let (replayed_tx, replayed_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = Framed::new(stream, TcpCodec::new());
        for (expected, reply) in [
            (Command::HelloRequest, Command::HelloResponse),
            (Command::ListenRequest, Command::ListenResponse),
            (Command::SubscribeRequest, Command::SubscribeResponse),
        ] {
            let request = socket.next().await.unwrap().unwrap();
            assert_eq!(request.header.cmd, expected);
            socket.send(response(reply, &request)).await.unwrap();
        }
        socket
            .send(Package {
                header: native_header(command, "old-session-delivery"),
                body: PackageBody::Text(r#"{"topic":"orders","body":"payload"}"#.into()),
            })
            .await
            .unwrap();
        entered.notified().await;
        drop(socket);
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = Framed::new(stream, TcpCodec::new());
        let hello = socket.next().await.unwrap().unwrap();
        assert_eq!(hello.header.cmd, Command::HelloRequest);
        socket
            .send(response(Command::HelloResponse, &hello))
            .await
            .unwrap();
        // Heartbeat proves the supervisor committed the new active generation.
        let heartbeat = socket.next().await.unwrap().unwrap();
        assert_eq!(heartbeat.header.cmd, Command::HeartbeatRequest);
        socket
            .send(response(Command::HeartbeatResponse, &heartbeat))
            .await
            .unwrap();
        release.add_permits(1);
        for (expected, reply) in [
            (Command::ListenRequest, Command::ListenResponse),
            (Command::SubscribeRequest, Command::SubscribeResponse),
        ] {
            loop {
                let frame = socket.next().await.unwrap().unwrap();
                if frame.header.cmd == Command::HeartbeatRequest {
                    socket
                        .send(response(Command::HeartbeatResponse, &frame))
                        .await
                        .unwrap();
                    continue;
                }
                assert_eq!(frame.header.cmd, expected, "old delivery crossed sessions");
                socket.send(response(reply, &frame)).await.unwrap();
                break;
            }
        }
        replayed_tx.send(()).unwrap();
        while let Some(frame) = socket.next().await {
            let frame = frame.unwrap();
            match frame.header.cmd {
                Command::HeartbeatRequest => socket
                    .send(response(Command::HeartbeatResponse, &frame))
                    .await
                    .unwrap(),
                Command::ClientGoodbyeRequest => break,
                command => panic!("old delivery was emitted after replay: {command:?}"),
            }
        }
    });
    let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
        .with_control_timeout(Duration::from_secs(1))
        .with_heartbeat_interval(Duration::from_millis(20))
        .with_reconnect(
            ReconnectPolicy::default()
                .with_max_retries(1)
                .with_initial_backoff(Duration::from_millis(10)),
        );
    let client = TcpClient::new(config).unwrap();
    let (consumer, kind) = if command == Command::RequestToClient {
        (
            client.request_consumer("group", handler).await.unwrap(),
            DeliveryType::Sync,
        )
    } else {
        (
            client.consumer("group", handler).await.unwrap(),
            DeliveryType::Async,
        )
    };
    consumer
        .subscribe(Subscription::new("orders").with_delivery_type(kind))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), replayed_rx)
        .await
        .unwrap()
        .unwrap();
    consumer.shutdown();
    consumer.join().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn tcp_unsubscribe_cannot_be_undone_by_concurrent_replay() {
    subscription_replay_control(false).await;
}

#[tokio::test]
async fn tcp_shutdown_interrupts_blocked_subscription_replay() {
    subscription_replay_control(true).await;
}

async fn subscription_replay_control(shutdown_during_replay: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let disconnect = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let (replaying_tx, replaying_rx) = tokio::sync::oneshot::channel();
    let (serialized_tx, serialized_rx) = tokio::sync::oneshot::channel();
    let server_disconnect = disconnect.clone();
    let server_release = release.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = Framed::new(stream, TcpCodec::new());
        for (expected, reply) in [
            (Command::HelloRequest, Command::HelloResponse),
            (Command::ListenRequest, Command::ListenResponse),
            (Command::SubscribeRequest, Command::SubscribeResponse),
        ] {
            let request = socket.next().await.unwrap().unwrap();
            assert_eq!(request.header.cmd, expected);
            socket.send(response(reply, &request)).await.unwrap();
        }
        server_disconnect.notified().await;
        drop(socket);
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = Framed::new(stream, TcpCodec::new());
        let hello = socket.next().await.unwrap().unwrap();
        socket
            .send(response(Command::HelloResponse, &hello))
            .await
            .unwrap();
        let listen = socket.next().await.unwrap().unwrap();
        assert_eq!(listen.header.cmd, Command::ListenRequest);
        socket
            .send(response(Command::ListenResponse, &listen))
            .await
            .unwrap();
        let replay = socket.next().await.unwrap().unwrap();
        assert_eq!(replay.header.cmd, Command::SubscribeRequest);
        replaying_tx.send(()).unwrap();
        if !shutdown_during_replay {
            assert!(
                tokio::time::timeout(Duration::from_millis(25), socket.next())
                    .await
                    .is_err(),
                "unsubscribe must wait until replay finishes"
            );
            serialized_tx.send(()).unwrap();
            server_release.acquire().await.unwrap().forget();
            socket
                .send(response(Command::SubscribeResponse, &replay))
                .await
                .unwrap();
            let request = socket.next().await.unwrap().unwrap();
            assert_eq!(request.header.cmd, Command::UnsubscribeRequest);
            socket
                .send(response(Command::UnsubscribeResponse, &request))
                .await
                .unwrap();
        }
        while let Some(frame) = socket.next().await {
            assert_eq!(frame.unwrap().header.cmd, Command::ClientGoodbyeRequest);
        }
    });
    let consumer = Arc::new(
        TcpClient::new(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_control_timeout(Duration::from_secs(2))
                .with_reconnect(
                    ReconnectPolicy::default().with_initial_backoff(Duration::from_millis(10)),
                ),
        )
        .unwrap()
        .consumer("group", |_: Message| async { Ok(()) })
        .await
        .unwrap(),
    );
    consumer
        .subscribe(Subscription::new("orders"))
        .await
        .unwrap();
    disconnect.notify_one();
    tokio::time::timeout(Duration::from_secs(3), replaying_rx)
        .await
        .unwrap()
        .unwrap();
    if !shutdown_during_replay {
        let role = consumer.clone();
        let unsubscribe = tokio::spawn(async move { role.unsubscribe_all().await });
        serialized_rx.await.unwrap();
        assert!(!unsubscribe.is_finished());
        release.add_permits(1);
        unsubscribe.await.unwrap().unwrap();
    }
    consumer.shutdown();
    tokio::time::timeout(Duration::from_millis(500), consumer.join())
        .await
        .expect("shutdown must interrupt replay, not wait for its control timeout")
        .unwrap();
    server.await.unwrap();
}

struct MockHttpRuntime {
    registered: std::sync::atomic::AtomicBool,
    heartbeat_entered: Notify,
    heartbeat_release: Semaphore,
    unsubscribed: Notify,
}

impl Default for MockHttpRuntime {
    fn default() -> Self {
        Self {
            registered: std::sync::atomic::AtomicBool::new(false),
            heartbeat_entered: Notify::new(),
            heartbeat_release: Semaphore::new(0),
            unsubscribed: Notify::new(),
        }
    }
}

async fn http_lifecycle_request(
    axum::extract::State(state): axum::extract::State<Arc<MockHttpRuntime>>,
    headers: http::HeaderMap,
) -> &'static str {
    use std::sync::atomic::Ordering;
    let code = headers["code"].to_str().unwrap().parse::<i32>().unwrap();
    if code == crate::common::status_code::RequestCode::SUBSCRIBE {
        state.registered.store(true, Ordering::SeqCst);
    } else if code == crate::common::status_code::RequestCode::UNSUBSCRIBE {
        state.registered.store(false, Ordering::SeqCst);
        state.unsubscribed.notify_one();
    } else if code == crate::common::status_code::RequestCode::HEARTBEAT {
        state.heartbeat_entered.notify_one();
        state.heartbeat_release.acquire().await.unwrap().forget();
        // Match Runtime HeartBeatProcessor: a heartbeat adds missing clients.
        state.registered.store(true, Ordering::SeqCst);
    }
    r#"{"retCode":0}"#
}

#[tokio::test]
async fn http_close_does_not_resurrect_registration_with_inflight_heartbeat() {
    use crate::{config::HttpConfig, HttpClient};
    use std::sync::atomic::Ordering;
    let state = Arc::new(MockHttpRuntime::default());
    let app = axum::Router::new()
        .route("/", axum::routing::post(http_lifecycle_request))
        .route(
            "/eventmesh/heartbeat",
            axum::routing::post(http_lifecycle_request),
        )
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client =
        HttpClient::new(HttpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())).unwrap();
    let registration = Arc::new(
        client
            .webhook_registration("group", "http://127.0.0.1:8080/callback")
            .unwrap(),
    );
    registration
        .subscribe_all([Subscription::new("orders")])
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(crate::config::DEFAULT_HEARTBEAT_INTERVAL).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(2), state.heartbeat_entered.notified())
        .await
        .unwrap();
    let close = {
        let registration = registration.clone();
        tokio::spawn(async move { registration.close().await })
    };
    // Closing must wait for the submitted heartbeat before unregistering.
    assert!(
        tokio::time::timeout(Duration::from_millis(25), state.unsubscribed.notified())
            .await
            .is_err()
    );
    assert!(!close.is_finished());
    state.heartbeat_release.add_permits(1);
    close.await.unwrap().unwrap();
    assert!(matches!(
        registration
            .subscribe_all([Subscription::new("orders")])
            .await,
        Err(crate::Error::ChannelClosed(_))
    ));
    server.abort();
    assert!(
        !state.registered.load(Ordering::SeqCst),
        "close returned success, but its older heartbeat recreated the remote subscription"
    );
}

struct PanickingPublisherHandler;

impl NotificationHandler for PanickingPublisherHandler {
    async fn notify(&self, _: Message) -> Result<()> {
        panic!("publisher handler failed");
    }
}

#[tokio::test]
async fn publisher_handler_panic_closes_its_failed_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = Framed::new(stream, TcpCodec::new());
        let hello = socket.next().await.unwrap().unwrap();
        socket
            .send(response(Command::HelloResponse, &hello))
            .await
            .unwrap();
        socket
            .send(Package {
                header: native_header(Command::ResponseToClient, "response-push"),
                body: PackageBody::Text(r#"{"topic":"orders","body":"payload"}"#.into()),
            })
            .await
            .unwrap();
        matches!(
            tokio::time::timeout(Duration::from_millis(150), socket.next()).await,
            Ok(None)
        )
    });
    let client = TcpClient::new(
        TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
            .with_reconnect(ReconnectPolicy::default().with_max_retries(0)),
    )
    .unwrap();
    let producer = client
        .producer_with_handler("group", PanickingPublisherHandler)
        .await
        .unwrap();
    let closed = server.await.unwrap();
    producer.shutdown();
    let error = producer.join().await.unwrap_err();
    assert!(error.to_string().contains("publisher handler failed"));
    assert!(closed, "panicked dispatch task left its connection and heartbeat running; no public wait reports the panic");
}

struct FailOncePublisherHandler(std::sync::atomic::AtomicBool);

impl NotificationHandler for FailOncePublisherHandler {
    async fn notify(&self, _: Message) -> Result<()> {
        if !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
            panic!("first publisher delivery failed");
        }
        Ok(())
    }
}

#[tokio::test]
async fn publisher_handler_recovers_and_join_can_be_cancelled() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (recovered_tx, recovered_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        for attempt in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = Framed::new(stream, TcpCodec::new());
            let hello = socket.next().await.unwrap().unwrap();
            socket
                .send(response(Command::HelloResponse, &hello))
                .await
                .unwrap();
            socket
                .send(Package {
                    header: native_header(Command::ResponseToClient, format!("push-{attempt}")),
                    body: PackageBody::Text(r#"{"topic":"orders","body":"payload"}"#.into()),
                })
                .await
                .unwrap();
            if attempt == 0 {
                assert!(
                    socket.next().await.is_none(),
                    "failed delivery must close without ACK"
                );
            } else {
                let ack = socket.next().await.unwrap().unwrap();
                assert_eq!(ack.header.cmd, Command::ResponseToClientAck);
                assert_eq!(ack.header.seq.as_deref(), Some("push-1"));
                recovered_tx.send(()).unwrap();
                while let Some(frame) = socket.next().await {
                    assert_eq!(frame.unwrap().header.cmd, Command::ClientGoodbyeRequest);
                }
                break;
            }
        }
    });
    let producer = TcpClient::new(
        TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap()).with_reconnect(
            ReconnectPolicy::default().with_initial_backoff(Duration::from_millis(10)),
        ),
    )
    .unwrap()
    .producer_with_handler(
        "group",
        FailOncePublisherHandler(std::sync::atomic::AtomicBool::new(false)),
    )
    .await
    .unwrap();
    // Cancelling a wait must retain the running handler and connection tasks.
    assert!(
        tokio::time::timeout(Duration::from_millis(5), producer.join())
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(3), recovered_rx)
        .await
        .unwrap()
        .unwrap();
    producer.shutdown();
    tokio::time::timeout(Duration::from_secs(3), producer.join())
        .await
        .expect("shutdown must stop both publisher tasks")
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn http_only_publishes_reuse_connections_by_default() {
    use crate::{
        config::{HttpConfig, DEFAULT_HEARTBEAT_INTERVAL},
        HttpClient,
    };
    use axum::{
        extract::{ConnectInfo, State},
        routing::post,
        Router,
    };
    use std::{collections::HashSet, net::SocketAddr};

    async fn advance(duration: Duration) {
        tokio::time::pause();
        tokio::time::advance(duration).await;
        tokio::time::resume();
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let record_peer = post(
        |State(tx): State<tokio::sync::mpsc::UnboundedSender<SocketAddr>>,
         ConnectInfo(peer): ConnectInfo<SocketAddr>,
         _: String| async move {
            tx.send(peer).unwrap();
            r#"{"retCode":0}"#
        },
    );
    let app = Router::new()
        .route("/", record_peer.clone())
        .route("/eventmesh/heartbeat", record_peer)
        .with_state(tx);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let defaults = HttpConfig::new(endpoint);
    let message = || crate::EventMeshMessage::new("orders", "payload").unwrap();
    for (config, reuse) in [
        (defaults.clone(), true),
        (defaults.with_publish_connection_reuse(false), false),
    ] {
        let client = HttpClient::new(config).unwrap();
        let registration = client
            .webhook_registration("group", "http://127.0.0.1:8080/callback")
            .unwrap();
        let producer = client.producer("a").unwrap();
        let other = client.clone().producer("b").unwrap();

        // Keep all five requests within the publish pool's 10s idle timeout.
        let until_tick = Duration::from_secs(5);
        advance(DEFAULT_HEARTBEAT_INTERVAL - until_tick).await;
        producer.publish(message()).await.unwrap();
        let first = rx.try_recv().unwrap();
        registration
            .subscribe_all([Subscription::new("orders")])
            .await
            .unwrap();
        let subscribe = rx.try_recv().unwrap();
        advance(until_tick).await;
        let heartbeat = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected a heartbeat")
            .unwrap();
        registration.close().await.unwrap();
        let unsubscribe = rx.try_recv().unwrap();
        let peers = HashSet::from([first, subscribe, heartbeat, unsubscribe]);
        assert_eq!(peers.len(), 4, "each control POST needs a fresh connection");

        other.publish(message()).await.unwrap();
        let second = rx.try_recv().unwrap();
        if reuse {
            assert_eq!(second, first, "producers should share the publish pool");
        } else {
            assert!(!peers.contains(&second), "publish reuse is disabled");
        }
    }
    server.abort();
}

#[tokio::test]
async fn http_registration_uses_one_turn_in_the_shared_weighted_round_robin_sequence() {
    use crate::{
        config::{EndpointSet, HttpConfig, LoadBalance},
        HttpClient,
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut endpoints = Vec::new();
    let mut servers = Vec::new();
    for index in 0..2 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        endpoints.push(Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap());
        let tx = tx.clone();
        let app = axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let tx = tx.clone();
                async move {
                    tx.send(index).unwrap();
                    r#"{"retCode":0}"#
                }
            }),
        );
        servers.push(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap()
        }));
    }
    let client = HttpClient::new(
        HttpConfig::new(EndpointSet::new(endpoints).unwrap())
            .with_load_balance(LoadBalance::WeightedRoundRobin),
    )
    .unwrap();
    let registration = client
        .webhook_registration("group", "http://127.0.0.1:8080/callback")
        .unwrap();
    let first = client.producer("a").unwrap();
    let second = client.clone().producer("b").unwrap();
    let message = || crate::EventMeshMessage::new("orders", "payload").unwrap();

    // Neither construction nor local validation consumes a turn.
    assert!(matches!(
        registration.subscribe_all([]).await,
        Err(crate::Error::InvalidArgument(_))
    ));
    first.publish(message()).await.unwrap();
    assert_eq!(rx.try_recv().unwrap(), 0);
    registration
        .subscribe_all([Subscription::new("orders")])
        .await
        .unwrap();
    assert_eq!(rx.try_recv().unwrap(), 1);

    // All later operations stay on node 1, including a new batch after removal.
    registration.resubscribe().await.unwrap();
    registration.unsubscribe_all().await.unwrap();
    registration
        .subscribe_all([Subscription::new("payments")])
        .await
        .unwrap();
    registration.close().await.unwrap();
    for _ in 0..4 {
        assert_eq!(rx.try_recv().unwrap(), 1);
    }
    second.publish(message()).await.unwrap();
    first.publish(message()).await.unwrap();
    assert_eq!(rx.try_recv().unwrap(), 0);
    assert_eq!(rx.try_recv().unwrap(), 1);
    for server in servers {
        server.abort();
    }
}
