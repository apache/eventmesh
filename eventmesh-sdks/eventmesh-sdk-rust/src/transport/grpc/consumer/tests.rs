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

use super::*;
use crate::common::ProtocolKey;
use crate::model::EventMeshMessage;
#[cfg(feature = "cloud_events")]
use crate::model::EventMeshProtocolType;
use crate::transport::grpc::codec::decode_message;

fn config() -> GrpcConfig {
    GrpcConfig::new(crate::config::Endpoint::new("127.0.0.1", 10_205).unwrap())
}

#[cfg(feature = "cloud_events")]
#[test]
fn fallback_text_requires_relabeling_before_reply() {
    use cloudevents::{AttributesWriter, EventBuilder, EventBuilderV10};

    let event = EventBuilderV10::new()
        .id("legacy")
        .source("urn:orders")
        .ty("orders.request")
        .subject("orders")
        .data("text/plain", "pong")
        .build()
        .unwrap();
    let mut request = codec::from_cloudevent(event, &config(), "requester").unwrap();
    request.attributes.insert(
        ProtocolKey::DATA_CONTENT_TYPE.into(),
        crate::proto_gen::attr_str("application/order+json"),
    );
    let mut reply = codec::decode_stream_frame(request.clone(), true)
        .unwrap()
        .unwrap();
    assert!(matches!(
        build_reply(reply.clone(), (&request).into(), &config(), "replies"),
        Err(Error::InvalidMessage(_))
    ));
    let Message::CloudEvent(event) = &mut reply else {
        panic!("expected a CloudEvent");
    };
    event.set_datacontenttype(Some("text/plain"));
    let kind = reply.kind();
    let wire = build_reply(reply, (&request).into(), &config(), "replies").unwrap();
    assert_eq!(
        codec::decode_request_reply(wire.clone()).unwrap().kind(),
        kind
    );
    assert_eq!(codec::get_text_data(wire.data).unwrap(), "pong");
}

#[tokio::test(start_paused = true)]
async fn reply_waiting_for_queue_capacity_reports_timeout() {
    let config = Arc::new(config());
    let timeout = config.request_timeout();
    let message = Message::from(EventMeshMessage::new("orders", "request").unwrap());
    let request = encode_message(message.clone(), &config, "producer").unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    tx.send(request.clone()).await.unwrap();
    let listener = Arc::new(|message: Message| async move { Ok(Some(message)) });
    let result = handle_one(
        ReplyMetadata::from(&request),
        message,
        listener,
        tx,
        config,
        Arc::new(GrpcConsumerOptions::new("consumer")),
    )
    .await;
    assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_err());
}

#[test]
fn public_message_rejects_unknown_protocol() {
    let mut wire = codec::from_event_mesh_message(
        EventMeshMessage::new("orders", "created").unwrap(),
        &config(),
        "producer",
    )
    .unwrap();
    wire.attributes.insert(
        ProtocolKey::PROTOCOL_TYPE.into(),
        crate::proto_gen::attr_str("openmessage"),
    );

    let error = decode_message(wire, false).unwrap_err();
    assert!(matches!(
        error,
        Error::Protocol {
            transport: "grpc",
            ..
        }
    ));
}

#[test]
fn native_reply_sequence_belongs_to_the_reply_even_with_an_http_request_alias() {
    let mut request = codec::from_event_mesh_message(
        EventMeshMessage::new("orders", "request").unwrap(),
        &config(),
        "producer",
    )
    .unwrap();
    request
        .attributes
        .insert("bizseqno".into(), crate::proto_gen::attr_str("old"));
    let reply = EventMeshMessage::new("orders", "answer")
        .unwrap()
        .with_biz_seq_no("reply")
        .with_unique_id("unique-reply");
    let mut wire = build_reply(reply.into(), (&request).into(), &config(), "responder").unwrap();
    assert!(!wire.attributes.contains_key("bizseqno"));
    // Older or foreign responders may still echo the request alias.
    wire.attributes
        .insert("bizseqno".into(), crate::proto_gen::attr_str("old"));
    for (seq, expected) in [("reply", "reply"), (" ", "old")] {
        wire.attributes
            .insert("seqnum".into(), crate::proto_gen::attr_str(seq));
        let decoded = codec::decode_request_reply(wire.clone())
            .unwrap()
            .into_event_mesh()
            .unwrap();
        assert_eq!(decoded.biz_seq_no(), Some(expected));
        assert_eq!(decoded.unique_id(), Some("unique-reply"));
        assert_eq!(decoded.get_prop("seqnum"), None);
        assert_eq!(decoded.get_prop("bizseqno"), None);
    }
}

#[test]
fn native_reply_restores_routing_without_inheriting_sender_credentials() {
    let mut request = codec::from_event_mesh_message(
        EventMeshMessage::new("orders", "request").unwrap(),
        &config(),
        "producer",
    )
    .unwrap();
    for (key, value) in [
        ("cluster", "request-cluster"),
        ("correlation99id", "request-id"),
        ("reply99to99client", "request-client"),
        ("msg99type", "stale"),
        ("req0sys", "request-system"),
        ("token", "sender-token"),
        ("passwd", "sender-password"),
    ] {
        request
            .attributes
            .insert(key.into(), crate::proto_gen::attr_str(value));
    }
    let decoded = decode_message(request.clone(), false)
        .unwrap()
        .into_event_mesh()
        .unwrap();
    assert_eq!(decoded.properties().len(), 1);
    assert_eq!(decoded.get_prop("msg99type"), Some("stale"));
    for key in ["token", "passwd"] {
        assert!(decoded.delivery_context().unwrap().attribute(key).is_none());
    }
    assert_eq!(
        decoded
            .delivery_context()
            .unwrap()
            .attribute("correlation99id"),
        Some("request-id")
    );

    let reply = build_reply(
        Message::from(EventMeshMessage::new("orders", "reply").unwrap()),
        (&request).into(),
        &config(),
        "reply-group",
    )
    .unwrap();
    assert_eq!(
        reply.attributes[ProtocolKey::PRODUCERGROUP],
        crate::proto_gen::attr_str("reply-group")
    );
    for key in ["cluster", "correlation99id", "reply99to99client", "req0sys"] {
        assert_eq!(reply.attributes.get(key), request.attributes.get(key));
    }
    assert!(!reply.attributes.contains_key("token"));
    assert!(!reply.attributes.contains_key("msg99type"));
    assert_eq!(
        reply.attributes[ProtocolKey::PASSWD],
        crate::proto_gen::attr_str(config().credentials().password())
    );
}

#[test]
fn native_reply_preserves_ttl_outside_publish_range() {
    let request = codec::from_event_mesh_message(
        EventMeshMessage::new("orders", "request").unwrap(),
        &config(),
        "producer",
    )
    .unwrap();
    let message = EventMeshMessage::new("orders", "reply")
        .unwrap()
        .with_ttl_millis(i64::from(i32::MAX) + 1);
    let reply = build_reply(message.into(), (&request).into(), &config(), "reply-group").unwrap();
    let decoded = codec::to_event_mesh_message(reply).unwrap();
    assert_eq!(decoded.ttl_millis(), Some(i64::from(i32::MAX) + 1));
    assert_eq!(decoded.content(), "reply");
}

fn consumer_with_tasks(
    driver: JoinHandle<Result<()>>,
    heartbeat: JoinHandle<Result<()>>,
) -> GrpcStreamConsumer {
    GrpcStreamConsumer {
        subscriptions: Arc::new(StreamSubscriptions::new(
            GrpcChannel::connect_lazy(config()).unwrap(),
            "consumer",
        )),
        heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat)),
        driver_handle: Mutex::new(BackgroundTask::new(driver)),
    }
}

#[tokio::test(start_paused = true)]
async fn stream_join_preserves_terminal_heartbeat_and_handler_failures() {
    let consumer = consumer_with_tasks(
        tokio::spawn(async { Err(Error::Timeout(Duration::from_secs(1))) }),
        tokio::spawn(async {
            Err(Error::Server {
                code: 20,
                message: "rejected".into(),
            })
        }),
    );
    assert!(matches!(
        consumer.join().await,
        Err(Error::Cleanup { operation, shutdown })
            if matches!(*operation, Error::Server { code: 20, .. })
            && matches!(*shutdown, Error::Timeout(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn concurrent_stream_joins_report_a_terminal_failure_only_once() {
    let consumer = consumer_with_tasks(
        tokio::spawn(async { Err(Error::Timeout(Duration::from_secs(1))) }),
        tokio::spawn(async { Ok(()) }),
    );
    let results = tokio::join!(consumer.join(), consumer.join());
    assert!(matches!(
        results,
        (Err(Error::Timeout(_)), Ok(())) | (Ok(()), Err(Error::Timeout(_)))
    ));
    consumer.join().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cancelled_stream_join_preserves_driver_failure() {
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let consumer = consumer_with_tasks(
        tokio::spawn(async move {
            released.await.unwrap();
            Err(Error::Server {
                code: 17,
                message: "driver failure".into(),
            })
        }),
        tokio::spawn(async { Ok(()) }),
    );
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_secs(1), consumer.join())
                .await
                .is_err()
        );
        consumer.shutdown();
    }
    release.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), consumer.join())
        .await
        .unwrap();
    assert!(matches!(result, Err(Error::Server { code: 17, .. })));
}

#[tokio::test(start_paused = true)]
async fn cancelled_stream_join_during_cleanup_preserves_driver_panic() {
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let consumer = consumer_with_tasks(
        tokio::spawn(async {
            panic!("driver regression");
        }),
        tokio::spawn(async move {
            released.await.unwrap();
            Ok(())
        }),
    );
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_secs(1), consumer.join())
                .await
                .is_err()
        );
        assert!(consumer.subscriptions.control.shutdown.is_cancelled());
    }
    release.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), consumer.join())
        .await
        .unwrap();
    assert!(matches!(result, Err(Error::ChannelClosed(message))
        if message.contains("driver regression")));
}

#[tokio::test(start_paused = true)]
async fn cancelled_webhook_join_preserves_heartbeat_panic() {
    let config = config();
    let consumer =
        GrpcWebhookConsumer::new(GrpcChannel::connect_lazy(config).unwrap(), "consumer").unwrap();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    *consumer.heartbeat_handle.lock().await = BackgroundTask::new(tokio::spawn(async move {
        released.await.unwrap();
        panic!("heartbeat regression");
    }));
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_secs(1), consumer.join())
                .await
                .is_err()
        );
        consumer.shutdown();
    }
    release.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), consumer.join())
        .await
        .unwrap();
    assert!(matches!(result, Err(Error::ChannelClosed(message))
        if message.contains("heartbeat regression")));
}

#[tokio::test]
async fn webhook_shutdown_then_join_preserves_task_panic() {
    let config = config();
    let consumer =
        GrpcWebhookConsumer::new(GrpcChannel::connect_lazy(config).unwrap(), "consumer").unwrap();
    *consumer.heartbeat_handle.lock().await = BackgroundTask::new(tokio::spawn(async {
        panic!("heartbeat panic");
    }));

    consumer.shutdown();
    let error = consumer.join().await.unwrap_err();
    assert!(matches!(error, Error::ChannelClosed(_)));
}

#[cfg(feature = "cloud_events")]
#[test]
fn cloud_event_reply_owns_its_status_time_and_schema() {
    use cloudevents::{AttributesReader, Data, EventBuilder, EventBuilderV10};

    let request = EventBuilderV10::new()
        .id("request")
        .source("urn:orders")
        .ty("order.requested")
        .subject("orders")
        .time("2025-01-01T00:00:00Z")
        .data_with_schema("text/plain", "https://example.org/request", "ping")
        .extension("statuscode", "processing")
        .extension("responsemessage", "received")
        .extension("tenant", "store")
        .build()
        .unwrap();
    let wire = codec::from_cloudevent(request.clone(), &config(), "producer").unwrap();
    let Some(Message::CloudEvent(delivered)) =
        codec::decode_stream_frame(wire.clone(), false).unwrap()
    else {
        panic!("expected a CloudEvent delivery")
    };
    assert_eq!(
        delivered.extension("statuscode"),
        request.extension("statuscode")
    );
    assert_eq!(
        delivered.extension("responsemessage"),
        request.extension("responsemessage")
    );
    let mut reply = EventBuilderV10::new()
        .id("reply")
        .source("urn:orders")
        .ty("order.accepted")
        .subject("orders")
        .data("application/json", r#"{"accepted":true}"#)
        .build()
        .unwrap();
    let fresh = build_reply(
        reply.clone().into(),
        (&wire).into(),
        &config(),
        "reply-group",
    )
    .unwrap();
    assert_eq!(
        fresh.attributes[ProtocolKey::PRODUCERGROUP],
        crate::proto_gen::attr_str("reply-group")
    );
    for key in [
        "tenant",
        "time",
        "dataschema",
        "statuscode",
        "responsemessage",
    ] {
        assert!(!fresh.attributes.contains_key(key), "inherited {key}");
    }
    reply.set_extension("statuscode", "approved");
    reply.set_extension("responsemessage", "done");
    let marked = build_reply(
        reply.clone().into(),
        (&wire).into(),
        &config(),
        "reply-group",
    )
    .unwrap();
    let Message::CloudEvent(decoded) = codec::decode_request_reply(marked).unwrap() else {
        panic!("expected a CloudEvent reply")
    };
    assert_eq!(
        decoded.extension("statuscode"),
        reply.extension("statuscode")
    );
    assert_eq!(
        decoded.extension("responsemessage"),
        reply.extension("responsemessage")
    );
    assert_eq!(decoded.time(), None);
    assert_eq!(
        decoded.data(),
        Some(&Data::Json(serde_json::json!({"accepted": true})))
    );
}

#[cfg(feature = "cloud_events")]
#[test]
fn fresh_reply_inherits_subject_but_neither_schema_nor_same_named_extension() {
    use cloudevents::{EventBuilder, EventBuilderV03, EventBuilderV10};

    let request = EventBuilderV03::new()
        .id("request")
        .source("urn:orders")
        .ty("order.requested")
        .subject("orders")
        .data_with_schema("text/plain", "https://example.org/request", "ping")
        .build()
        .unwrap();
    let wire = codec::from_cloudevent(request, &config(), "producer").unwrap();
    let reply = EventBuilderV10::new()
        .id("reply")
        .source("urn:orders")
        .ty("order.accepted")
        .data("text/plain", "pong")
        .build()
        .unwrap();
    let result = build_reply(
        reply.clone().into(),
        (&wire).into(),
        &config(),
        "reply-group",
    )
    .unwrap();
    assert_eq!(codec::get_subject(&result), "orders");
    assert!(!result.attributes.contains_key("schemaurl"));

    let mut request = reply.clone();
    request.set_extension("schemaurl", "business");
    let wire = codec::from_cloudevent(request, &config(), "producer").unwrap();
    let result = build_reply(reply.into(), (&wire).into(), &config(), "reply-group").unwrap();
    assert!(!result.attributes.contains_key("schemaurl"));
}

#[cfg(feature = "cloud_events")]
#[test]
fn public_message_preserves_cloud_event_protocol_and_reply_metadata() {
    use cloudevents::{EventBuilder, EventBuilderV10};

    let event = EventBuilderV10::new()
        .id("event-1")
        .source("urn:test")
        .ty("orders.created")
        .subject("orders")
        .data("application/json", serde_json::json!({"status": "created"}))
        .build()
        .expect("build event");
    let original = Message::CloudEvent(event);
    let mut request =
        encode_message(original, &config(), "producer").expect("encode CloudEvent request");
    request.attributes.insert(
        "correlation99id".into(),
        crate::proto_gen::attr_str("request-7"),
    );
    request
        .attributes
        .insert("token".into(), crate::proto_gen::attr_str("sender-token"));
    request.attributes.insert(
        "passwd".into(),
        crate::proto_gen::attr_str("sender-password"),
    );
    let decoded = decode_message(request.clone(), false).expect("decode CloudEvent request");
    let Message::CloudEvent(delivery) = &decoded else {
        panic!("expected a CloudEvent");
    };
    for key in ["token", "passwd"] {
        assert!(delivery.extension(key).is_none());
    }
    let reply =
        build_reply(decoded, (&request).into(), &config(), "reply-group").expect("encode reply");
    assert!(!reply.attributes.contains_key("token"));
    assert_eq!(
        reply.attributes[ProtocolKey::PASSWD],
        crate::proto_gen::attr_str(config().credentials().password())
    );
    assert_eq!(
        reply
            .attributes
            .get(ProtocolKey::PROTOCOL_TYPE)
            .map(crate::proto_gen::attr_as_str)
            .as_deref(),
        Some(EventMeshProtocolType::CloudEvents.as_str())
    );
    assert_eq!(
        reply
            .attributes
            .get("correlation99id")
            .map(crate::proto_gen::attr_as_str)
            .as_deref(),
        Some("request-7")
    );
}
