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

//! Exercise the client against a local HTTP/2 peer that can withhold the
//! response body or stop reading replies without closing the connection.

use std::time::Duration;

use prost::Message as _;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::codec;
use crate::common::ProtocolKey;
use crate::config::{Endpoint, GrpcConfig, GrpcConsumerOptions};
use crate::proto_gen::{attr_as_str, attr_str, PbCloudEvent};
use crate::{
    DeliveryMode, DeliveryType, Error, EventMeshMessage, GrpcChannel, GrpcProducer,
    GrpcStreamConsumer, GrpcWebhookConsumer, Message, Subscription,
};

const DEADLINE: Duration = Duration::from_millis(250);
const TEST_LIMIT: Duration = Duration::from_secs(3);

fn config(port: u16) -> GrpcConfig {
    GrpcConfig::new(Endpoint::new("127.0.0.1", port).unwrap()).with_request_timeout(DEADLINE)
}

fn delivery(content: &str, with_sequence: bool) -> Vec<u8> {
    let message = EventMeshMessage::new("orders", content).unwrap();
    let mut event = codec::from_event_mesh_message(message, &config(10205), "producer").unwrap();
    if !with_sequence {
        event.attributes.remove(ProtocolKey::SEQ_NUM);
    }
    frame(&event)
}

fn frame(event: &PbCloudEvent) -> Vec<u8> {
    // gRPC uncompressed frame prefix followed by the protobuf message.
    let mut bytes = vec![0];
    bytes.extend_from_slice(&(event.encoded_len() as u32).to_be_bytes());
    event.encode(&mut bytes).unwrap();
    bytes
}

// HTTP/2 DATA chunks can split or combine gRPC frames.
fn take_frame(data: &mut Vec<u8>) -> Option<PbCloudEvent> {
    let end = 5 + u32::from_be_bytes(data.get(1..5)?.try_into().unwrap()) as usize;
    let event = PbCloudEvent::decode(data.get(5..end)?).unwrap();
    data.drain(..end);
    Some(event)
}

async fn peer(deliveries: Vec<u8>, finish: bool) -> GrpcChannel {
    peer_with_config(deliveries, finish, config).await
}

async fn peer_with_config(
    deliveries: Vec<u8>,
    finish: bool,
    config: impl FnOnce(u16) -> GrpcConfig,
) -> GrpcChannel {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut connection = h2::server::handshake(socket).await.unwrap();
        let (_request, mut respond) = connection.accept().await.unwrap().unwrap();
        let headers = http::Response::builder()
            .header("content-type", "application/grpc")
            .body(())
            .unwrap();
        let mut stream = respond.send_response(headers, false).unwrap();
        if !deliveries.is_empty() {
            stream.send_data(deliveries.into(), false).unwrap();
        }
        if finish {
            let mut trailers = http::HeaderMap::new();
            trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
            stream.send_trailers(trailers).unwrap();
        }
        // Drive HTTP/2 without releasing the request stream's flow-control window.
        while connection.accept().await.is_some() {}
    });
    GrpcChannel::connect(config(port)).await.unwrap()
}

#[tokio::test]
async fn default_receive_limit_leaves_room_for_delivery_metadata() {
    // A 4 MiB payload plus its protobuf envelope exceeds tonic's own default.
    assert_eq!(config(10205).max_decoding_message_size(), 8 * 1024 * 1024);
    let size = 4 * 1024 * 1024;
    let response = delivery(&"x".repeat(size), true);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open(
        peer(response.clone(), false).await,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        move |message: Message| {
            tx.send(message).unwrap();
            async { Ok(()) }
        },
    )
    .await
    .unwrap();
    let Some(received) = timeout(TEST_LIMIT, rx.recv()).await.unwrap() else {
        panic!("stream ended before dispatch: {:?}", consumer.join().await);
    };
    assert_eq!(received.into_event_mesh().unwrap().content().len(), size);
    consumer.shutdown();
    consumer.join().await.unwrap();

    let producer = GrpcProducer::new(peer(response, true).await, "producer").unwrap();
    let request = EventMeshMessage::new("orders", "ping").unwrap();
    let reply = producer
        .request_reply_with_timeout(request, TEST_LIMIT)
        .await
        .unwrap();
    assert_eq!(reply.into_event_mesh().unwrap().content().len(), size);
}

#[tokio::test]
async fn custom_receive_limit_checks_each_protobuf_envelope() {
    let response = delivery("reply", true);
    // The five-byte gRPC prefix is outside the configured limit.
    let size = response.len() - 5;
    let smaller = |port| config(port).with_max_decoding_message_size(size - 1);
    let exact = |port| config(port).with_max_decoding_message_size(size);

    let channel = peer_with_config(response.clone(), true, exact).await;
    channel.heartbeat(PbCloudEvent::default()).await.unwrap();
    let channel = peer_with_config(response.clone(), true, smaller).await;
    assert!(matches!(
        channel.heartbeat(PbCloudEvent::default()).await,
        Err(Error::Grpc { code: 11, .. })
    ));

    let channel = peer_with_config(response.clone(), true, smaller).await;
    let producer = GrpcProducer::new(channel, "producer").unwrap();
    let request = EventMeshMessage::new("orders", "ping").unwrap();
    assert!(matches!(
        producer.request_reply(request).await,
        Err(Error::Grpc { code: 11, .. })
    ));

    let consumer = GrpcStreamConsumer::open(
        peer_with_config(response, true, smaller).await,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        |_: Message| async { panic!("oversized delivery reached handler") },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(TEST_LIMIT, consumer.join()).await.unwrap(),
        Err(Error::Grpc { code: 11, .. })
    ));
}

#[tokio::test]
async fn unary_deadline_includes_waiting_for_the_body_after_headers() {
    let producer = GrpcProducer::new(peer(Vec::new(), false).await, "producer").unwrap();
    let operation = producer.publish(EventMeshMessage::new("orders", "order").unwrap());
    let result = timeout(TEST_LIMIT, operation).await.unwrap();
    assert!(matches!(result, Err(Error::Timeout(value)) if value == DEADLINE));
}

#[tokio::test]
async fn missing_stream_headers_report_the_open_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut connection = h2::server::handshake(socket).await.unwrap();
        let _pending = connection.accept().await;
        // Keep the call open without sending response headers.
        std::future::pending::<()>().await;
    });
    let channel = GrpcChannel::connect(config(port)).await.unwrap();
    tokio::time::pause();
    let open = || {
        GrpcStreamConsumer::open(
            channel.clone(),
            GrpcConsumerOptions::new("orders"),
            [Subscription::new("orders")],
            |_: Message| async { Ok(()) },
        )
    };
    {
        // A pending open excludes duplicates, then releases its reservation
        // when its caller abandons the future.
        let pending = open();
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = &mut pending => panic!("stream opened without headers"),
            _ = std::future::ready(()) => {}
        }
        assert!(matches!(open().await, Err(Error::Unsupported(_))));
    }
    for _ in 0..2 {
        assert!(matches!(open().await, Err(Error::Timeout(d)) if d == Duration::from_secs(15)));
    }
    server.abort();
}

#[tokio::test]
async fn unencodable_grpc_deadlines_fail_locally() {
    let config = config(10205);
    for timeout in [Duration::from_secs(100_000_000 * 3600), Duration::MAX] {
        let invalid = config.clone().with_request_timeout(timeout);
        assert!(matches!(
            GrpcChannel::connect(invalid).await,
            Err(Error::Config(_))
        ));

        let producer = GrpcProducer::new(
            GrpcChannel::connect_lazy(config.clone()).unwrap(),
            "producer",
        )
        .unwrap();
        let message = EventMeshMessage::new("orders", "order").unwrap();
        assert!(matches!(
            producer.request_reply_with_timeout(message, timeout).await,
            Err(Error::InvalidArgument(_))
        ));
    }
}

#[tokio::test]
async fn native_request_ttl_limit_does_not_apply_to_publish_or_batch() {
    let message = |ttl| {
        EventMeshMessage::new("orders", "order")
            .unwrap()
            .with_ttl_millis(ttl)
    };
    let max = i64::from(i32::MAX);
    let producer =
        GrpcProducer::new(peer(delivery("receipt", true), true).await, "producer").unwrap();
    for ttl in [-1, 0, max + 1] {
        assert!(matches!(
            producer.request_reply(message(ttl)).await,
            Err(Error::InvalidMessage(reason)) if reason.contains("ttl")
        ));
        assert!(matches!(
            producer.request_reply_with_timeout(message(ttl), DEADLINE).await,
            Err(Error::InvalidMessage(reason)) if reason.contains("ttl")
        ));
    }
    producer.request_reply(message(max)).await.unwrap();

    let mut ack = PbCloudEvent::default();
    ack.attributes
        .insert(ProtocolKey::GRPC_RESPONSE_CODE.into(), attr_str("0"));
    for batch in [false, true] {
        let producer = GrpcProducer::new(peer(frame(&ack), true).await, "producer").unwrap();
        let event = message(max + 1);
        if batch {
            producer.publish_batch([event]).await.unwrap();
        } else {
            producer.publish(event).await.unwrap();
        }
    }
}

#[cfg(feature = "cloud_events")]
#[tokio::test]
async fn only_cloud_event_requests_require_a_positive_int32_ttl() {
    use cloudevents::{event::ExtensionValue, EventBuilder, EventBuilderV10};

    let event = |ttl| {
        EventBuilderV10::new()
            .id("request")
            .source("urn:orders")
            .ty("order.created")
            .subject("orders")
            .data("text/plain", "order")
            .extension("ttl", ttl)
            .build()
            .unwrap()
    };
    let reply = delivery("receipt", true);
    let producer = GrpcProducer::new(peer(reply, true).await, "producer").unwrap();
    for ttl in [
        ExtensionValue::Integer(0),
        ExtensionValue::Integer(i64::from(i32::MAX) + 1),
        ExtensionValue::String("2147483648".into()),
        ExtensionValue::String("-1".into()),
        ExtensionValue::String("bad".into()),
        ExtensionValue::Boolean(true),
    ] {
        let request = event(ttl);
        // Publish and handler reply encoders can still forward the original extension.
        codec::from_cloudevent(request.clone(), &config(10205), "producer").unwrap();
        assert!(matches!(
            producer.request_reply(request).await,
            Err(Error::InvalidMessage(reason)) if reason.contains("ttl")
        ));
    }
    let accepted = event(ExtensionValue::Integer(i64::from(i32::MAX)));
    producer.request_reply(accepted).await.unwrap();
}

#[tokio::test]
async fn request_reply_distinguishes_missing_invalid_and_rejected_status() {
    let message = EventMeshMessage::new("orders", "payload").unwrap();
    let config = config(10205);
    for status in [None, Some("0"), Some("17"), Some("bad"), Some("4294967296")] {
        let mut reply = codec::from_event_mesh_message(message.clone(), &config, "group").unwrap();
        if let Some(value) = status {
            reply.attributes.insert(
                ProtocolKey::GRPC_RESPONSE_CODE.into(),
                crate::proto_gen::attr_str(value),
            );
        }
        let producer = GrpcProducer::new(peer(frame(&reply), true).await, "p").unwrap();
        let result = producer.request_reply(message.clone()).await;
        match status {
            None | Some("0") => assert_eq!(
                result.unwrap().as_event_mesh().unwrap().content(),
                "payload"
            ),
            Some("17") => assert!(matches!(result, Err(Error::Server { code: 17, .. }))),
            _ => assert!(
                matches!(result, Err(Error::Protocol { .. })),
                "{status:?} -> {result:?}"
            ),
        }
    }
}

#[cfg(feature = "cloud_events")]
#[tokio::test]
async fn java_text_reply_preserves_mislabeled_payload_and_business_status() {
    use cloudevents::{AttributesReader, Data, EventBuilder, EventBuilderV10};

    let event = EventBuilderV10::new()
        .id("reply")
        .source("urn:orders")
        .ty("order.accepted")
        .subject("orders")
        .data("text/plain", "pong")
        .extension("statuscode", "201")
        .extension("responsemessage", "created")
        .build()
        .unwrap();
    let mut wire = codec::from_cloudevent(event, &config(10205), "producer").unwrap();
    // Java SubStreamHandler overrides the label without changing textData.
    codec::mark_as_reply(&mut wire);
    wire.attributes
        .insert("datacontenttype".into(), attr_str("application/json"));
    let producer = GrpcProducer::new(peer(frame(&wire), true).await, "p").unwrap();
    let reply = producer
        .request_reply(EventMeshMessage::new("orders", "ping").unwrap())
        .await
        .unwrap();
    let Message::CloudEvent(reply) = reply else {
        panic!("expected a CloudEvent reply")
    };
    assert_eq!(reply.datacontenttype(), Some("application/json"));
    assert_eq!(reply.data(), Some(&Data::String("pong".into())));
    assert_eq!(reply.extension("statuscode").unwrap().to_string(), "201");
    assert_eq!(
        reply.extension("responsemessage").unwrap().to_string(),
        "created"
    );
    // New publishes drop the reply marker. Ordinary consumers require valid JSON.
    let (channel, mut requests) = control_peer([Code("0")]).await;
    let forwarder = GrpcProducer::new(channel, "forwarder").unwrap();
    let result = forwarder.publish(reply).await;
    assert!(
        matches!(result, Err(Error::InvalidMessage(_))),
        "a mislabeled JSON payload must be rejected before publish: {result:?}"
    );
    assert!(requests.try_recv().is_err());
    // The same frame on the responder's stream indicates a rejected reply.
    assert!(matches!(
        codec::decode_stream_frame(wire, false),
        Err(Error::Server { code: 201, .. })
    ));
}

#[cfg(feature = "cloud_events")]
#[tokio::test]
async fn json_text_fallback_delivers_plain_text_then_valid_json_on_the_same_stream() {
    use cloudevents::{AttributesReader, Data, EventBuilder, EventBuilderV10};

    let mut frames = Vec::new();
    for body in ["pong", r#"{"ok":true}"#] {
        let event = EventBuilderV10::new()
            .id("reply")
            .source("urn:orders")
            .ty("order.accepted")
            .subject("orders")
            .data("text/plain", body)
            .build()
            .unwrap();
        let mut wire = codec::from_cloudevent(event, &config(10205), "producer").unwrap();
        wire.attributes.insert(
            ProtocolKey::DATA_CONTENT_TYPE.into(),
            attr_str("application/json"),
        );
        frames.extend(frame(&wire));
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open(
        peer(frames, true).await,
        GrpcConsumerOptions::new("consumer").with_json_text_fallback(true),
        [Subscription::new("orders")],
        move |message: Message| {
            tx.send(message).unwrap();
            async { Ok(()) }
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(TEST_LIMIT, consumer.join()).await.unwrap(),
        Err(Error::ChannelClosed(_))
    ));
    for data in [
        Data::String("pong".into()),
        Data::Json(serde_json::json!({"ok":true})),
    ] {
        let Message::CloudEvent(event) = rx.try_recv().unwrap() else {
            panic!("expected a CloudEvent");
        };
        assert_eq!(event.datacontenttype(), Some("application/json"));
        assert_eq!(event.data(), Some(&data));
    }
}

#[tokio::test]
async fn unique_id_is_sufficient_for_a_stream_delivery() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open(
        peer(delivery("order", false), true).await,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        move |message: Message| {
            tx.send(message).unwrap();
            async { Ok(()) }
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(TEST_LIMIT, consumer.join()).await.unwrap(),
        Err(Error::ChannelClosed(_))
    ));
    let request = rx.try_recv().unwrap().into_event_mesh().unwrap();
    assert_eq!(request.content(), "order");
    assert!(request.unique_id().is_some());
    assert!(request.biz_seq_no().is_none());
}

#[tokio::test]
async fn mixed_stream_replies_only_on_some_and_drains_before_reporting_failure() {
    let mut control = PbCloudEvent::default();
    control
        .attributes
        .insert(ProtocolKey::GRPC_RESPONSE_CODE.into(), attr_str("0"));
    let notice = EventMeshMessage::new("orders", "notice").unwrap();
    let mut notice = codec::from_event_mesh_message(notice, &config(10205), "p").unwrap();
    // A Java publisher can supply these keys on a notification. A request
    // from a different storage backend may have neither.
    notice
        .attributes
        .insert("correlation99id".into(), attr_str("id"));
    notice
        .attributes
        .insert("reply99to99client".into(), attr_str("client"));
    let frames = [
        frame(&control),
        frame(&notice),
        delivery("query", true),
        delivery("error", true),
        delivery("late", true),
    ]
    .concat();
    let (channel, server) = reply_peer(frames, false).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open_mixed(
        channel,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        move |message| {
            let tx = tx.clone();
            async move {
                let order = message.into_event_mesh()?;
                tx.send(order.content().to_owned()).unwrap();
                match order.content() {
                    "notice" => Ok(None),
                    "query" => Ok(Some(EventMeshMessage::new(order.topic(), "answer")?.into())),
                    "error" => Err(Error::InvalidMessage("handler failed".into())),
                    _ => panic!("unexpected delivery"),
                }
            }
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(TEST_LIMIT, consumer.join()).await.unwrap(),
        Err(Error::InvalidMessage(reason)) if reason == "handler failed"
    ));
    assert_eq!(rx.try_recv().unwrap(), "notice");
    assert_eq!(rx.try_recv().unwrap(), "query");
    assert_eq!(rx.try_recv().unwrap(), "error");
    assert!(rx.try_recv().is_err());
    let reply = timeout(TEST_LIMIT, server).await.unwrap().unwrap();
    assert_eq!(codec::get_text_data(reply.data).unwrap(), "answer");
    assert!(!reply.attributes.contains_key("correlation99id"));
    assert!(!reply.attributes.contains_key("reply99to99client"));
}

#[tokio::test]
async fn mixed_stream_without_replies_does_not_wait_for_peer_to_finish() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open_mixed(
        peer(delivery("notice", true), false).await,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders").with_delivery_type(DeliveryType::Sync)],
        move |_| {
            tx.send(()).unwrap();
            async { Ok(None) }
        },
    )
    .await
    .unwrap();
    timeout(TEST_LIMIT, rx.recv()).await.unwrap().unwrap();
    consumer.shutdown();
    timeout(TEST_LIMIT, consumer.join()).await.unwrap().unwrap();
}

#[tokio::test]
async fn unexpected_stream_eof_does_not_hide_a_handler_failure() {
    let consumer = GrpcStreamConsumer::open(
        peer(delivery("order", true), true).await,
        GrpcConsumerOptions::new("consumer").with_max_concurrent_handlers(2),
        [Subscription::new("orders")],
        |_: Message| async {
            tokio::task::yield_now().await;
            Err(Error::InvalidMessage("handler failed".into()))
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(TEST_LIMIT, consumer.join()).await.unwrap(),
        Err(Error::InvalidMessage(reason)) if reason == "handler failed"
    ));
}

#[tokio::test]
async fn serial_failure_stops_dispatch_even_if_another_delivery_is_buffered() {
    let frames = [delivery("first", true), delivery("second", true)].concat();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open(
        peer(frames, true).await,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        move |message: Message| {
            tx.send(message).unwrap();
            async {
                tokio::task::yield_now().await;
                Err(Error::InvalidMessage("handler failed".into()))
            }
        },
    )
    .await
    .unwrap();
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::InvalidMessage(_))));
    assert_eq!(
        rx.try_recv().unwrap().into_event_mesh().unwrap().content(),
        "first"
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn blocked_reply_sender_does_not_prevent_shutdown() {
    let frames = (0..80).flat_map(|_| delivery("order", true)).collect();
    let consumer = GrpcStreamConsumer::open_requests(
        peer(frames, false).await,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders").with_delivery_type(DeliveryType::Sync)],
        |_: Message| async { Ok(EventMeshMessage::new("orders", "x".repeat(65536))?.into()) },
    )
    .await
    .unwrap();
    // The peer never reads the request, so the reply channel eventually fills.
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Timeout(value)) if value == DEADLINE));
}

// Like Runtime, finish the response only after the client half-closes.
// Read through the HTTP/2 window so even a large reply can reach the peer.
async fn reply_peer(
    deliveries: Vec<u8>,
    reject: bool,
) -> (GrpcChannel, tokio::task::JoinHandle<PbCloudEvent>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut connection = h2::server::handshake(socket).await.unwrap();
        let (request, mut respond) = connection.accept().await.unwrap().unwrap();
        tokio::spawn(async move { while connection.accept().await.is_some() {} });
        let headers = http::Response::builder()
            .header("content-type", "application/grpc")
            .body(())
            .unwrap();
        let mut stream = respond.send_response(headers, false).unwrap();
        stream.send_data(deliveries.into(), false).unwrap();
        let mut body = request.into_body();
        let mut data = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk.expect("client reset the stream before half-close");
            body.flow_control().release_capacity(chunk.len()).unwrap();
            data.extend_from_slice(&chunk);
        }
        let mut reply = None;
        while let Some(event) = take_frame(&mut data) {
            if event.attributes.get(ProtocolKey::SUB_MESSAGE_TYPE)
                == Some(&attr_str(ProtocolKey::SUBSCRIPTION_REPLY))
            {
                assert!(reply.replace(event).is_none(), "unexpected second reply");
            }
        }
        assert!(data.is_empty(), "incomplete gRPC frame at half-close");
        let mut reply = reply.expect("missing reply at half-close");
        if reject {
            reply
                .attributes
                .insert(ProtocolKey::GRPC_RESPONSE_CODE.into(), attr_str("7"));
            stream.send_data(frame(&reply).into(), false).unwrap();
        }
        let mut trailers = http::HeaderMap::new();
        trailers.insert("grpc-status", "0".parse().unwrap());
        stream.send_trailers(trailers).unwrap();
        reply
    });
    (GrpcChannel::connect(config(port)).await.unwrap(), server)
}

struct SkippedDeliveries(mpsc::UnboundedSender<u64>);

impl tracing::field::Visit for SkippedDeliveries {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "skipped_deliveries" {
            self.0.send(value).unwrap();
        }
    }

    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SkippedDeliveries {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().level() == &tracing::Level::WARN {
            event.record(&mut Self(self.0.clone()));
        }
    }
}

async fn shutdown_during_reply(
    channel: GrpcChannel,
    size: usize,
    expected_skipped: Option<u64>,
) -> crate::Result<()> {
    use tracing_subscriber::layer::SubscriberExt;

    let (tx, mut warnings) = mpsc::unbounded_channel();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(SkippedDeliveries(tx)),
    );
    let (entered, mut started) = mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open_requests(
        channel,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        move |_: Message| {
            let (resume, wait) = tokio::sync::oneshot::channel();
            entered.send(resume).unwrap();
            async move {
                wait.await.unwrap();
                Ok(EventMeshMessage::new("orders", "x".repeat(size))?.into())
            }
        },
    )
    .await
    .unwrap();
    let resume = timeout(TEST_LIMIT, started.recv()).await.unwrap().unwrap();
    consumer.shutdown();
    resume.send(()).unwrap();
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(started.try_recv().is_err(), "dispatched during shutdown");
    assert_eq!(warnings.try_recv().ok(), expected_skipped);
    assert!(warnings.try_recv().is_err(), "duplicate warning");
    result
}

#[tokio::test]
async fn shutdown_drains_replies_and_reports_late_rejections() {
    let mut control = PbCloudEvent::default();
    control
        .attributes
        .insert(ProtocolKey::GRPC_RESPONSE_CODE.into(), attr_str("0"));
    for (size, reject, skipped) in [
        (100_000, false, Some(2)),
        (4, true, Some(2)),
        (4, false, None),
    ] {
        let mut frames = [delivery("query", true), frame(&control)].concat();
        if skipped.is_some() {
            frames.extend(delivery("late", true));
            frames.extend(delivery("late without sequence", false));
        }
        let (channel, server) = reply_peer(frames, reject).await;
        let result = shutdown_during_reply(channel, size, skipped).await;
        if reject {
            assert!(
                matches!(result, Err(Error::Server { code: 7, .. })),
                "{result:?}"
            );
        } else {
            result.unwrap();
        }
        let reply = timeout(TEST_LIMIT, server).await.unwrap().unwrap();
        assert_eq!(codec::get_text_data(reply.data).unwrap(), "x".repeat(size));
    }
}

#[tokio::test]
async fn shutdown_bounds_the_wait_for_reply_stream_completion() {
    let frames = [delivery("query", true), delivery("late", true)].concat();
    let result = shutdown_during_reply(peer(frames, false).await, 4, Some(1)).await;
    assert!(
        matches!(result, Err(Error::Timeout(value)) if value == DEADLINE),
        "{result:?}"
    );
}

async fn assert_sibling_reply_survives_failure(concurrency: usize) {
    let frames = [delivery("ok", true), delivery("err", true)].concat();
    // A late rejection must not hide the handler error that stopped dispatch.
    let (channel, server) = reply_peer(frames, true).await;
    let failed = std::sync::Arc::new(tokio::sync::Notify::new());
    let consumer = GrpcStreamConsumer::open_requests(
        channel,
        GrpcConsumerOptions::new("consumer").with_max_concurrent_handlers(concurrency),
        [Subscription::new("orders")],
        move |message: Message| {
            let failed = failed.clone();
            async move {
                if message.into_event_mesh()?.content() == "err" {
                    failed.notify_one();
                    return Err(Error::InvalidMessage("handler failed".into()));
                }
                if concurrency > 1 {
                    // Keep the successful handler in flight until its sibling fails.
                    failed.notified().await;
                }
                Ok(EventMeshMessage::new("orders", "x".repeat(100_000))?.into())
            }
        },
    )
    .await
    .unwrap();
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::InvalidMessage(reason)) if reason == "handler failed"));
    let reply = timeout(TEST_LIMIT, server).await.unwrap().unwrap();
    assert_eq!(
        codec::get_text_data(reply.data).unwrap(),
        "x".repeat(100_000)
    );
}

#[tokio::test]
async fn serial_failure_preserves_previous_reply() {
    assert_sibling_reply_survives_failure(1).await;
}

#[tokio::test]
async fn concurrent_failure_preserves_in_flight_reply() {
    assert_sibling_reply_survives_failure(2).await;
}

#[tokio::test]
async fn decode_failure_preserves_previous_reply() {
    let mut bad = PbCloudEvent::default();
    bad.attributes
        .insert(ProtocolKey::UNIQUE_ID.into(), attr_str("bad"));
    bad.attributes
        .insert(ProtocolKey::PROTOCOL_TYPE.into(), attr_str("unknown"));
    let frames = [delivery("ok", true), frame(&bad)].concat();
    let (channel, server) = reply_peer(frames, false).await;
    let consumer = GrpcStreamConsumer::open_requests(
        channel,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        |_: Message| async { Ok(EventMeshMessage::new("orders", "x".repeat(100_000))?.into()) },
    )
    .await
    .unwrap();
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(
        result,
        Err(Error::Protocol {
            transport: "grpc",
            ..
        })
    ));
    let reply = timeout(TEST_LIMIT, server).await.unwrap().unwrap();
    assert_eq!(
        codec::get_text_data(reply.data).unwrap(),
        "x".repeat(100_000)
    );
}

#[tokio::test]
async fn group_validation_only_requires_a_reply_group_for_request_handlers() {
    let channel = GrpcChannel::connect_lazy(config(10205)).unwrap();
    assert!(matches!(
        GrpcProducer::new(channel.clone(), " "),
        Err(Error::Config(_))
    ));
    assert!(matches!(
        GrpcWebhookConsumer::new(channel.clone(), " "),
        Err(Error::Config(_))
    ));
    let options = GrpcConsumerOptions::new("orders").with_reply_producer_group(" ");
    let orders = [Subscription::new("orders")];
    let reply = |message: Message| async move { Ok(message) };
    let mixed = |_: Message| async { Ok(None) };
    let notify = |_: Message| async { Ok(()) };
    assert!(matches!(
        GrpcStreamConsumer::open_requests(channel.clone(), options.clone(), orders.clone(), reply)
            .await,
        Err(Error::Config(_))
    ));
    assert!(matches!(
        GrpcStreamConsumer::open_mixed(channel, options.clone(), orders.clone(), mixed).await,
        Err(Error::Config(_))
    ));
    let consumer = GrpcStreamConsumer::open(peer(Vec::new(), false).await, options, orders, notify)
        .await
        .unwrap();
    consumer.shutdown();
    consumer.join().await.unwrap();
}

#[tokio::test]
async fn webhook_rejects_sync_before_opening_a_registration_rpc() {
    let consumer = GrpcWebhookConsumer::new(
        GrpcChannel::connect_lazy(config(10205)).unwrap(),
        "consumer",
    )
    .unwrap();
    let items = [
        Subscription::new("async"),
        Subscription::new("sync").with_delivery_type(DeliveryType::Sync),
    ];
    let result = consumer
        .subscribe(items, "http://127.0.0.1:8080/callback")
        .await;
    assert!(matches!(result, Err(Error::Unsupported(_))));
    consumer.shutdown();
    consumer.join().await.unwrap();
}

#[test]
fn webhook_constructor_without_tokio_returns_a_configuration_error() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let channel = {
        let _guard = runtime.enter();
        GrpcChannel::connect_lazy(config(10205)).unwrap()
    };
    let result = GrpcWebhookConsumer::new(channel, "consumer");
    assert!(matches!(result, Err(Error::Config(message)) if message.contains("Tokio")));
}

#[tokio::test]
async fn stream_unregisters_every_topic_in_one_rpc() {
    let (channel, mut requests) = control_peer([Code("0")]).await;
    let items = [Subscription::new("orders"), Subscription::new("payments")];
    let consumer = GrpcStreamConsumer::open(
        channel,
        GrpcConsumerOptions::new("consumer"),
        [items[0].clone()],
        |_: Message| async { Ok(()) },
    )
    .await
    .unwrap();
    // Repeating a subscription queues it again without duplicating the
    // topic in the set tracked for unsubscribe and heartbeat replay.
    for item in &items {
        consumer.subscribe(item.clone()).await.unwrap();
    }
    for _ in 0..3 {
        let (method, _) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
        assert_eq!(method, "subscribeStream");
    }
    consumer.unsubscribe_all().await.unwrap();
    let (method, event) = requests.try_recv().unwrap();
    assert_eq!(method, "unsubscribe");
    assert!(!event.attributes.contains_key(ProtocolKey::URL));
    let body = codec::get_text_data(event.data).unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<Subscription>>(&body).unwrap(),
        items
    );
    timeout(TEST_LIMIT, consumer.join()).await.unwrap().unwrap();
    assert!(requests.try_recv().is_err());
}

const CALLBACK: &str = "http://127.0.0.1:8080/webhook";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlReply {
    Code(&'static str),
    Grpc(tonic::Code),
    Missing,
    Pending,
    PendingWithoutEof,
    Reset,
}

use ControlReply::{Code, Missing, Pending};

type ControlRequests = mpsc::UnboundedReceiver<(String, PbCloudEvent)>;

// A successful unary gRPC response can still carry a Runtime rejection.
// Capture the requested method and message to check replay and cleanup.
async fn control_peer<const N: usize>(codes: [ControlReply; N]) -> (GrpcChannel, ControlRequests) {
    control_peer_with_config(codes, config).await
}

async fn control_peer_with_config<const N: usize>(
    codes: [ControlReply; N],
    config: impl FnOnce(u16) -> GrpcConfig,
) -> (GrpcChannel, ControlRequests) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut connection = h2::server::handshake(socket).await.unwrap();
        let mut codes = codes.into_iter();
        let mut subscription_streams = Vec::new();
        while let Some(Ok((request, mut respond))) = connection.accept().await {
            let method = request.uri().path().rsplit('/').next().unwrap().to_owned();
            let tx = tx.clone();
            let headers = http::Response::builder()
                .header("content-type", "application/grpc")
                .body(())
                .unwrap();
            let mut body = request.into_body();
            if method == "subscribeStream" {
                subscription_streams.push(respond.send_response(headers, false).unwrap());
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    while let Some(Ok(chunk)) = body.data().await {
                        data.extend_from_slice(&chunk);
                        while let Some(event) = take_frame(&mut data) {
                            tx.send((method.clone(), event)).unwrap();
                        }
                    }
                });
                continue;
            }
            let code = codes.next().expect("unexpected control RPC");
            // Runtime closes the shared emitter before the unsubscribe RPC completes.
            if method == "unsubscribe" && code != ControlReply::PendingWithoutEof {
                if let Some(mut stream) = subscription_streams.pop() {
                    let mut trailers = http::HeaderMap::new();
                    trailers.insert("grpc-status", "0".parse().unwrap());
                    stream.send_trailers(trailers).unwrap();
                }
            }
            tokio::spawn(async move {
                let mut data = Vec::new();
                while let Some(chunk) = body.data().await {
                    data.extend_from_slice(&chunk.unwrap());
                }
                let event = PbCloudEvent::decode(&data[5..]).unwrap();
                tx.send((method, event)).unwrap();
                if let ControlReply::Grpc(status) = code {
                    let mut headers = headers;
                    headers.headers_mut().insert(
                        "grpc-status",
                        i32::from(status).to_string().parse().unwrap(),
                    );
                    respond.send_response(headers, true).unwrap();
                    return;
                }
                if code == ControlReply::Reset {
                    respond.send_reset(h2::Reason::INTERNAL_ERROR);
                    return;
                }
                let mut response = PbCloudEvent::default();
                if matches!(code, Pending | ControlReply::PendingWithoutEof) {
                    let _ = std::future::poll_fn(|cx| respond.poll_reset(cx)).await;
                    return;
                }
                if let Code(code) = code {
                    response
                        .attributes
                        .insert("statuscode".into(), attr_str(code));
                }
                let mut stream = respond.send_response(headers, false).unwrap();
                stream.send_data(frame(&response).into(), false).unwrap();
                let mut trailers = http::HeaderMap::new();
                trailers.insert("grpc-status", "0".parse().unwrap());
                stream.send_trailers(trailers).unwrap();
            });
        }
    });
    (GrpcChannel::connect(config(port)).await.unwrap(), rx)
}

async fn registered_webhook<const N: usize>(
    replies: [ControlReply; N],
) -> (GrpcWebhookConsumer, ControlRequests) {
    let (channel, mut requests) = control_peer(replies).await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    consumer
        .subscribe([Subscription::new("orders")], CALLBACK)
        .await
        .unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "subscribe");
    (consumer, requests)
}

// Jump between ticks while leaving time running for real network I/O.
async fn advance_heartbeat(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn channel_clones_exclude_overlapping_streams_and_release_their_topics() {
    let (channel, mut requests) = control_peer([Code("0")]).await;
    let open = |group: &str, items: Vec<Subscription>| {
        GrpcStreamConsumer::open(
            channel.clone(),
            GrpcConsumerOptions::new(group),
            items,
            |_: Message| async { Ok(()) },
        )
    };
    let orders = Subscription::new("orders");
    let bills = Subscription::new("bills");
    let refunds = Subscription::new("refunds");
    let first = open("group", vec![orders.clone()]).await.unwrap();
    let _peer = open("peer", vec![orders.clone()]).await.unwrap();
    for mode in [DeliveryMode::Cluster, DeliveryMode::Broadcast] {
        let conflict = orders.clone().with_delivery_mode(mode);
        assert!(matches!(
            open("group", vec![bills.clone(), conflict]).await,
            Err(Error::Unsupported(_))
        ));
    }
    // The rejected batch did not retain its non-conflicting topic.
    let second = open("group", vec![bills.clone()]).await.unwrap();
    assert!(matches!(
        second.subscribe(orders).await,
        Err(Error::Unsupported(_))
    ));
    second.subscribe(refunds.clone()).await.unwrap();
    assert!(matches!(
        first.subscribe(refunds.clone()).await,
        Err(Error::Unsupported(_))
    ));
    for _ in 0..4 {
        let (method, _) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
        assert_eq!(method, "subscribeStream");
    }

    second.unsubscribe_all().await.unwrap();
    let reopen = || open("group", vec![bills.clone(), refunds.clone()]);
    let replacement = reopen().await.unwrap();
    second.join().await.unwrap();
    drop(second);
    assert!(matches!(reopen().await, Err(Error::Unsupported(_))));
    drop(replacement);
    let current = reopen().await.unwrap();
    current.shutdown();
    current.join().await.unwrap();
    let _next = reopen().await.unwrap();
}

async fn stream_with_early_eof(code: ControlReply) -> (GrpcStreamConsumer, ControlRequests) {
    let (channel, mut requests) = control_peer([code]).await;
    let consumer = GrpcStreamConsumer::open(
        channel,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        |_: Message| async { Ok(()) },
    )
    .await
    .unwrap();
    let (method, _) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(method, "subscribeStream");
    (consumer, requests)
}

#[tokio::test]
async fn stream_eof_during_unsubscribe_needs_a_successful_removal() {
    for code in [Code("0"), Code("18"), Pending] {
        let (consumer, _requests) = stream_with_early_eof(code).await;
        let result = consumer.unsubscribe_all().await;
        let joined = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
        match code {
            Code("0") => {
                result.unwrap();
                joined.unwrap();
            }
            Code("18") => {
                assert!(matches!(result, Err(Error::Server { code: 18, .. })));
                assert!(matches!(joined, Err(Error::ChannelClosed(_))));
            }
            _ => {
                assert!(matches!(result, Err(Error::Timeout(_))));
                assert!(matches!(joined, Err(Error::ChannelClosed(_))));
            }
        }
    }
}

#[tokio::test]
async fn abandoned_unsubscribe_cannot_hide_eof_or_block_join() {
    for cancelled in [true, false] {
        let (consumer, mut requests) = stream_with_early_eof(Pending).await;
        let mut removal = Box::pin(consumer.unsubscribe_all());
        tokio::select! {
            result = &mut removal => panic!("unsubscribe completed: {result:?}"),
            request = timeout(TEST_LIMIT, requests.recv()) => {
                assert_eq!(request.unwrap().unwrap().0, "unsubscribe");
            }
        }
        // An unpolled future retains the control lock and cannot time itself out.
        if cancelled {
            drop(removal);
        }
        assert!(matches!(
            timeout(TEST_LIMIT, consumer.join()).await.unwrap(),
            Err(Error::ChannelClosed(_))
        ));
    }
}

#[tokio::test]
async fn shutdown_during_unsubscribe_keeps_the_topic_reserved_until_the_rpc_finishes() {
    let (channel, mut requests) = control_peer([ControlReply::PendingWithoutEof]).await;
    let open = || {
        GrpcStreamConsumer::open(
            channel.clone(),
            GrpcConsumerOptions::new("consumer"),
            [Subscription::new("orders")],
            |_: Message| async { Ok(()) },
        )
    };
    let consumer = open().await.unwrap();
    let (method, _) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(method, "subscribeStream");
    let mut removal = Box::pin(consumer.unsubscribe_all());
    tokio::select! {
        result = &mut removal => panic!("unsubscribe completed: {result:?}"),
        request = timeout(TEST_LIMIT, requests.recv()) => {
            assert_eq!(request.unwrap().unwrap().0, "unsubscribe");
        }
    }
    consumer.shutdown();
    timeout(TEST_LIMIT, consumer.join()).await.unwrap().unwrap();
    assert!(matches!(open().await, Err(Error::Unsupported(_))));
    assert!(matches!(removal.await, Err(Error::Timeout(_))));
    let _replacement = open().await.unwrap();
}

#[tokio::test]
async fn failed_webhook_change_preserves_heartbeat_and_cleanup_for_other_urls() {
    let other = "http://127.0.0.1:8080/other";
    let returns = [Subscription::new("returns")];
    let orders = [Subscription::new("orders")];
    for failure in [Code("17"), Code("18"), Pending, ControlReply::Reset] {
        let (consumer, mut requests) = if failure == Code("18") {
            let (consumer, mut requests) = registered_webhook([
                Code("0"),
                Code("0"),
                failure,
                Code("0"),
                Code("0"),
                Code("0"),
            ])
            .await;
            consumer.subscribe(returns.clone(), other).await.unwrap();
            assert_eq!(requests.try_recv().unwrap().0, "subscribe");
            (consumer, requests)
        } else {
            registered_webhook([Code("0"), failure, Code("0"), Code("0"), Code("0")]).await
        };
        if failure == Code("18") {
            assert!(matches!(
                consumer.unsubscribe(returns.clone(), other).await,
                Err(Error::Server { code: 18, .. })
            ));
        } else {
            let result = consumer.subscribe(returns.clone(), other).await;
            assert!(matches!(
                (failure, result),
                (Code("17"), Err(Error::Server { code: 17, .. }))
                    | (Pending, Err(Error::Timeout(_)))
                    | (ControlReply::Reset, Err(Error::Grpc { .. }))
            ));
        }
        let (_, event) = requests.try_recv().unwrap();
        assert_eq!(attr_as_str(&event.attributes[ProtocolKey::URL]), other);

        // The other callback still needs heartbeats and cleanup.
        advance_heartbeat(10).await;
        expect_webhook_request(&mut requests, "heartbeat", &orders).await;
        consumer.unsubscribe(returns.clone(), other).await.unwrap();
        assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");
        consumer.close().await.unwrap();
        expect_webhook_request(&mut requests, "unsubscribe", &orders).await;
    }
}

#[tokio::test]
async fn webhook_validation_rejections_preserve_the_original_registration() {
    let (consumer, _requests) =
        registered_webhook([Code("0"), Code("20"), Code("6"), Code("7"), Code("0")]).await;
    assert!(matches!(
        consumer
            .subscribe([Subscription::new("returns")], CALLBACK)
            .await,
        Err(Error::Server { code: 20, .. })
    ));
    for expected in [6, 7] {
        assert!(matches!(
            consumer.unsubscribe([Subscription::new("orders")], CALLBACK).await,
            Err(Error::Server { code, .. }) if code == expected
        ));
    }
    consumer.close().await.unwrap();
}

#[tokio::test]
async fn webhook_restart_failure_requires_explicit_removal_before_retry() {
    let (channel, mut requests) = control_peer([
        Code("17"),
        Code("7"),
        Code("0"),
        Code("0"),
        Code("30"),
        Code("17"),
        Code("0"),
    ])
    .await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let subscribe = || consumer.subscribe([Subscription::new("orders")], CALLBACK);
    assert!(matches!(
        subscribe().await,
        Err(Error::Server { code: 17, .. })
    ));
    let unsubscribe = || consumer.unsubscribe([Subscription::new("orders")], CALLBACK);
    assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
    assert!(matches!(
        unsubscribe().await,
        Err(Error::Server { code: 7, .. })
    ));
    assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
    unsubscribe().await.unwrap();
    subscribe().await.unwrap();
    advance_heartbeat(10).await;
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Server { code: 17, .. })));
    consumer.close().await.unwrap();
    for method in [
        "subscribe",
        "unsubscribe",
        "unsubscribe",
        "subscribe",
        "heartbeat",
        "subscribe",
        "unsubscribe",
    ] {
        assert_eq!(requests.try_recv().unwrap().0, method);
    }
}

#[tokio::test]
async fn webhook_restart_failure_blocks_an_earlier_unconfirmed_registration() {
    let (channel, mut requests) = control_peer([Pending, Code("17"), Code("0")]).await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let orders = [Subscription::new("orders")];
    let subscribe = || consumer.subscribe(orders.clone(), CALLBACK);
    assert!(matches!(subscribe().await, Err(Error::Timeout(_))));
    assert!(matches!(
        subscribe().await,
        Err(Error::Server { code: 17, .. })
    ));
    assert!(matches!(subscribe().await, Err(Error::Unsupported(_))));
    assert!(matches!(
        consumer.close().await,
        Err(Error::UnconfirmedSubscriptions { topics }) if topics == ["orders"]
    ));
    consumer.unsubscribe(orders, CALLBACK).await.unwrap();
    consumer.close().await.unwrap();
    for method in ["subscribe", "subscribe", "unsubscribe"] {
        assert_eq!(requests.try_recv().unwrap().0, method);
    }
}

#[tokio::test]
async fn webhook_heartbeat_rejects_invalid_or_nonzero_status() {
    for code in [Missing, Code("invalid"), Code("17")] {
        for replay in [false, true] {
            let (consumer, mut requests) = if replay {
                registered_webhook([Code("0"), Code("30"), code]).await
            } else {
                registered_webhook([Code("0"), code]).await
            };
            advance_heartbeat(10).await;
            let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
            if code == Code("17") {
                assert!(matches!(result, Err(Error::Server { code: 17, .. })));
            } else {
                assert!(matches!(result, Err(Error::Protocol { .. })));
            }
            assert_eq!(requests.try_recv().unwrap().0, "heartbeat");
            if replay {
                assert_eq!(requests.try_recv().unwrap().0, "subscribe");
            }
        }
    }
}

#[tokio::test]
async fn conflicting_subscriptions_leave_the_original_registration_intact() {
    let (channel, mut requests) = control_peer([Code("0"), Code("0")]).await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let orders = Subscription::new("orders");
    let changed = orders.clone().with_delivery_mode(DeliveryMode::Broadcast);
    assert!(matches!(
        consumer
            .subscribe([orders.clone(), changed.clone()], CALLBACK)
            .await,
        Err(Error::InvalidArgument(_))
    ));
    consumer
        .subscribe([orders.clone()], CALLBACK)
        .await
        .unwrap();
    assert!(matches!(
        consumer.subscribe([changed.clone()], CALLBACK).await,
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        consumer
            .subscribe(
                [Subscription::new("payments"), orders.clone()],
                "http://127.0.0.1:8080/other"
            )
            .await,
        Err(Error::Unsupported(reason)) if reason.contains("orders")
    ));
    assert!(matches!(
        consumer.unsubscribe([changed], CALLBACK).await,
        Err(Error::InvalidArgument(_))
    ));
    assert!(matches!(
        consumer
            .unsubscribe([orders.clone()], "http://127.0.0.1:8080/other")
            .await,
        Err(Error::InvalidArgument(_))
    ));
    consumer.unsubscribe([orders], CALLBACK).await.unwrap();
    consumer.shutdown();
    consumer.join().await.unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "subscribe");
    assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn dedicated_streams_dispatch_independently_of_subscription_type() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (channel, server) = reply_peer(delivery("query", true), false).await;
    let requests = GrpcStreamConsumer::open_requests(
        channel,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        move |message: Message| {
            tx.send(message.clone()).unwrap();
            async move { Ok(message) }
        },
    )
    .await
    .unwrap();
    requests
        .subscribe(Subscription::new("payments"))
        .await
        .unwrap();
    let query = timeout(TEST_LIMIT, rx.recv()).await.unwrap().unwrap();
    assert_eq!(query.into_event_mesh().unwrap().content(), "query");
    requests.shutdown();
    requests.join().await.unwrap();
    server.await.unwrap();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let sync = |topic| Subscription::new(topic).with_delivery_type(DeliveryType::Sync);
    let notifications = GrpcStreamConsumer::open(
        peer(delivery("notice", true), false).await,
        GrpcConsumerOptions::new("consumer"),
        [sync("orders")],
        move |message: Message| {
            tx.send(message).unwrap();
            async { Ok(()) }
        },
    )
    .await
    .unwrap();
    notifications.subscribe(sync("payments")).await.unwrap();
    let notice = timeout(TEST_LIMIT, rx.recv()).await.unwrap().unwrap();
    assert_eq!(notice.into_event_mesh().unwrap().content(), "notice");
    notifications.shutdown();
    notifications.join().await.unwrap();
}

#[tokio::test]
async fn stream_rejects_conflicting_modes_before_sending() {
    let orders = Subscription::new("orders");
    let changed = orders.clone().with_delivery_mode(DeliveryMode::Broadcast);
    let channel = GrpcChannel::connect_lazy(config(10205)).unwrap();
    assert!(matches!(
        GrpcStreamConsumer::open(
            channel,
            GrpcConsumerOptions::new("consumer"),
            [orders.clone(), changed.clone()],
            |_: Message| async { Ok(()) }
        )
        .await,
        Err(Error::InvalidArgument(_))
    ));
    let consumer = GrpcStreamConsumer::open(
        peer(Vec::new(), false).await,
        GrpcConsumerOptions::new("consumer"),
        [orders],
        |_: Message| async { Ok(()) },
    )
    .await
    .unwrap();
    assert!(matches!(
        consumer.subscribe(changed).await,
        Err(Error::Unsupported(_))
    ));
    consumer.shutdown();
    consumer.join().await.unwrap();
}

#[tokio::test]
async fn webhook_close_retries_only_failed_urls_and_reuses_the_original_modes() {
    let other = "http://127.0.0.1:8080/payments";
    let (channel, mut requests) = control_peer([
        Code("0"),
        Code("0"),
        Code("0"),
        Code("17"),
        Code("0"),
        Code("0"),
    ])
    .await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let orders = Subscription::new("orders").with_delivery_mode(DeliveryMode::Broadcast);
    let returns = Subscription::new("returns");
    let payments = Subscription::new("payments");
    for (url, item) in [
        (CALLBACK, &orders),
        (other, &payments),
        (CALLBACK, &returns),
    ] {
        consumer.subscribe([item.clone()], url).await.unwrap();
        assert_eq!(requests.try_recv().unwrap().0, "subscribe");
    }
    // Stopping local work should leave remote cleanup possible.
    consumer.shutdown();
    assert!(matches!(
        consumer.close().await,
        Err(Error::Server { code: 17, .. })
    ));
    assert!(matches!(
        consumer.subscribe([orders.clone()], CALLBACK).await,
        Err(Error::ChannelClosed(_))
    ));
    consumer.close().await.unwrap();
    consumer.close().await.unwrap();

    let mut removals = Vec::new();
    while let Ok((method, event)) = requests.try_recv() {
        assert_eq!(method, "unsubscribe");
        let url = attr_as_str(&event.attributes[ProtocolKey::URL]);
        let mut items: Vec<Subscription> =
            serde_json::from_str(&codec::get_text_data(event.data).unwrap()).unwrap();
        items.sort_by(|a, b| a.topic.cmp(&b.topic));
        match url.as_str() {
            CALLBACK => assert_eq!(items, [orders.clone(), returns.clone()]),
            _ => {
                assert_eq!(url, other);
                assert_eq!(items, std::slice::from_ref(&payments));
            }
        }
        removals.push(url);
    }
    assert_eq!(removals.len(), 3);
    assert_ne!(removals[0], removals[1]);
    assert_eq!(removals[0], removals[2]);
}

#[tokio::test]
async fn webhook_close_drains_replay_before_unregistering() {
    let (channel, mut requests) = control_peer([Code("0"), Code("30"), Code("0"), Code("0")]).await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let orders = Subscription::new("orders").with_delivery_mode(DeliveryMode::Broadcast);
    consumer
        .subscribe([orders.clone()], CALLBACK)
        .await
        .unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "subscribe");
    advance_heartbeat(10).await;
    let heartbeat = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(heartbeat.0, "heartbeat");
    consumer.close().await.unwrap();
    for expected in ["subscribe", "unsubscribe"] {
        let (method, event) = requests.try_recv().unwrap();
        assert_eq!(method, expected);
        assert_eq!(attr_as_str(&event.attributes[ProtocolKey::URL]), CALLBACK);
        assert_eq!(
            serde_json::from_str::<Vec<Subscription>>(&codec::get_text_data(event.data).unwrap())
                .unwrap(),
            std::slice::from_ref(&orders)
        );
    }
}

#[tokio::test]
async fn webhook_close_reports_both_heartbeat_and_cleanup_failures() {
    let (consumer, mut requests) =
        registered_webhook([Code("0"), Code("17"), Code("42"), Code("0")]).await;
    advance_heartbeat(10).await;
    let heartbeat = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(heartbeat.0, "heartbeat");
    let result = consumer.close().await;
    assert!(matches!(
        result,
        Err(Error::Cleanup { operation, shutdown })
            if matches!(*operation, Error::Server { code: 42, .. })
                && matches!(*shutdown, Error::Server { code: 17, .. })
    ));
    consumer.close().await.unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");
    assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");
}

#[tokio::test]
async fn stream_replays_on_the_original_sender_and_reports_heartbeat_rejection() {
    let (channel, mut requests) = control_peer([Code("30"), Code("30"), Code("17")]).await;
    let consumer = GrpcStreamConsumer::open(
        channel,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        |_: Message| async { Ok(()) },
    )
    .await
    .unwrap();
    let (method, initial) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(method, "subscribeStream");
    advance_heartbeat(10).await;
    let (method, heartbeat) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(method, "heartbeat");
    let items: serde_json::Value =
        serde_json::from_str(&codec::get_text_data(heartbeat.data).unwrap()).unwrap();
    assert_eq!(items[0]["url"], crate::common::constants::SDK_STREAM_URL);
    let (method, replay) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(method, "subscribeStream");
    assert_eq!(
        codec::get_text_data(initial.data).unwrap(),
        codec::get_text_data(replay.data).unwrap()
    );
    assert!(!replay.attributes.contains_key(ProtocolKey::URL));
    advance_heartbeat(30).await;
    for expected in ["heartbeat", "subscribeStream"] {
        let (method, _) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
        assert_eq!(method, expected);
    }
    advance_heartbeat(30).await;
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Server { code: 17, .. })));
}

#[tokio::test]
async fn short_heartbeat_period_applies_to_the_first_and_subsequent_ticks() {
    let (channel, mut requests) = control_peer_with_config([Code("0"); 4], |port| {
        config(port).with_heartbeat_interval(Duration::from_secs(4))
    })
    .await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let items = [Subscription::new("orders")];
    consumer.subscribe(items.clone(), CALLBACK).await.unwrap();
    expect_webhook_request(&mut requests, "subscribe", &items).await;
    for _ in 0..2 {
        advance_heartbeat(4).await;
        expect_webhook_request(&mut requests, "heartbeat", &items).await;
    }
    consumer.close().await.unwrap();
    expect_webhook_request(&mut requests, "unsubscribe", &items).await;
}

#[tokio::test]
async fn webhook_replays_on_each_consecutive_resubscribe_heartbeat() {
    let (consumer, mut requests) = registered_webhook([
        Code("0"),
        Code("30"),
        Code("0"),
        Code("30"),
        Code("0"),
        Code("0"),
        Code("0"),
    ])
    .await;
    let orders = [Subscription::new("orders")];
    for seconds in [10, 30] {
        advance_heartbeat(seconds).await;
        expect_webhook_request(&mut requests, "heartbeat", &orders).await;
        expect_webhook_request(&mut requests, "subscribe", &orders).await;
    }
    advance_heartbeat(30).await;
    expect_webhook_request(&mut requests, "heartbeat", &orders).await;
    consumer.close().await.unwrap();
    expect_webhook_request(&mut requests, "unsubscribe", &orders).await;
    consumer.join().await.unwrap();
}

#[tokio::test]
async fn webhook_replay_uses_only_the_remaining_url_after_unsubscribe() {
    let (consumer, mut requests) = registered_webhook([
        Code("0"),
        Code("0"),
        Code("30"),
        Code("0"),
        Code("0"),
        Code("0"),
        Code("30"),
        Code("0"),
        Code("0"),
    ])
    .await;
    let other = "http://127.0.0.1:8081/other";
    let returns = [Subscription::new("returns")];
    consumer.subscribe(returns.clone(), other).await.unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "subscribe");

    advance_heartbeat(10).await;
    let (method, _) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(method, "heartbeat");
    let mut replayed = Vec::new();
    for _ in 0..2 {
        let (method, event) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
        assert_eq!(method, "subscribe");
        replayed.push(attr_as_str(&event.attributes[ProtocolKey::URL]));
    }
    replayed.sort_unstable();
    assert_eq!(replayed, [CALLBACK, other]);
    consumer.unsubscribe(returns, other).await.unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");

    let orders = [Subscription::new("orders")];
    advance_heartbeat(30).await;
    expect_webhook_request(&mut requests, "heartbeat", &orders).await;
    expect_webhook_request(&mut requests, "subscribe", &orders).await;
    consumer.close().await.unwrap();
    expect_webhook_request(&mut requests, "unsubscribe", &orders).await;
}

#[tokio::test]
async fn webhook_close_consumes_an_unobserved_heartbeat_failure_once() {
    let (consumer, mut requests) = registered_webhook([Code("0"), Code("17"), Code("0")]).await;
    advance_heartbeat(10).await;
    expect_webhook_request(&mut requests, "heartbeat", &[Subscription::new("orders")]).await;
    assert!(matches!(
        consumer.close().await,
        Err(Error::Server { code: 17, .. })
    ));
    expect_webhook_request(&mut requests, "unsubscribe", &[Subscription::new("orders")]).await;
    consumer.join().await.unwrap();
    consumer.close().await.unwrap();
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn intervening_heartbeat_success_or_transport_failure_allows_another_replay() {
    for intervening in [
        Code("0"),
        ControlReply::Grpc(tonic::Code::Unavailable),
        Pending,
    ] {
        let (consumer, mut requests) = registered_webhook([
            Code("0"),
            Code("30"),
            Code("0"),
            intervening,
            Code("30"),
            Code("0"),
            Code("0"),
        ])
        .await;
        for (seconds, replay) in [(10, true), (30, false), (30, true)] {
            advance_heartbeat(seconds).await;
            let items = [Subscription::new("orders")];
            expect_webhook_request(&mut requests, "heartbeat", &items).await;
            if replay {
                expect_webhook_request(&mut requests, "subscribe", &items).await;
            }
        }
        consumer.close().await.unwrap();
        assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");
    }
}

#[tokio::test]
async fn transient_webhook_replay_failure_can_retry_on_the_next_request() {
    let (consumer, mut requests) = registered_webhook([
        Code("0"),
        Code("30"),
        ControlReply::Grpc(tonic::Code::Unavailable),
        Code("30"),
        Code("0"),
        Code("0"),
    ])
    .await;
    for seconds in [10, 30] {
        advance_heartbeat(seconds).await;
        for method in ["heartbeat", "subscribe"] {
            expect_webhook_request(&mut requests, method, &[Subscription::new("orders")]).await;
        }
    }
    consumer.close().await.unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");
}

#[tokio::test]
async fn transient_webhook_replay_failure_allows_other_urls_and_preserves_terminal_errors() {
    let other = "http://127.0.0.1:8081/other";
    let unavailable = ControlReply::Grpc(tonic::Code::Unavailable);
    let (consumer, mut requests) = registered_webhook([
        Code("0"),
        Code("0"),
        Code("30"),
        unavailable,
        Code("0"),
        Code("30"),
        unavailable,
        Code("17"),
        Code("0"),
        Code("0"),
    ])
    .await;
    consumer
        .subscribe([Subscription::new("returns")], other)
        .await
        .unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "subscribe");

    // The first URL fails on both ticks. The second succeeds once, then
    // returns a Runtime rejection that must take precedence over Unavailable.
    for seconds in [10, 30] {
        advance_heartbeat(seconds).await;
        let (method, _) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
        assert_eq!(method, "heartbeat");
        for url in [CALLBACK, other] {
            let (method, event) = timeout(TEST_LIMIT, requests.recv())
                .await
                .expect("each active URL must get a replay attempt")
                .unwrap();
            assert_eq!(method, "subscribe");
            assert_eq!(attr_as_str(&event.attributes[ProtocolKey::URL]), url);
        }
    }
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Server { code: 17, .. })));
    consumer.close().await.unwrap();
    for url in [CALLBACK, other] {
        let (method, event) = requests.try_recv().unwrap();
        assert_eq!(method, "unsubscribe");
        assert_eq!(attr_as_str(&event.attributes[ProtocolKey::URL]), url);
    }
}

#[tokio::test]
async fn heartbeat_retries_unavailable_then_surfaces_permanent_grpc_status() {
    use tonic::Code::{PermissionDenied, Unauthenticated, Unavailable, Unimplemented};

    for status in [PermissionDenied, Unauthenticated, Unimplemented] {
        let (consumer, mut requests) = registered_webhook([
            Code("0"),
            ControlReply::Grpc(Unavailable),
            ControlReply::Grpc(status),
        ])
        .await;
        for seconds in [10, 30] {
            advance_heartbeat(seconds).await;
            let (method, _) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
            assert_eq!(method, "heartbeat");
        }
        let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
        assert!(matches!(result, Err(Error::Grpc { code, .. }) if code == i32::from(status)));
    }
}

#[tokio::test]
async fn permanent_grpc_status_on_webhook_replay_ends_heartbeat_and_allows_cleanup() {
    let status = tonic::Code::InvalidArgument;
    let (consumer, mut requests) =
        registered_webhook([Code("0"), Code("30"), ControlReply::Grpc(status), Code("0")]).await;
    advance_heartbeat(10).await;
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Grpc { code, .. }) if code == i32::from(status)));
    consumer.close().await.unwrap();
    for method in ["heartbeat", "subscribe", "unsubscribe"] {
        assert_eq!(requests.try_recv().unwrap().0, method);
    }
}

#[tokio::test]
async fn webhook_heartbeat_timeout_leaves_the_next_tick_active() {
    let (consumer, mut requests) =
        registered_webhook([Code("0"), Pending, Code("0"), Code("0")]).await;
    for seconds in [10, 30] {
        advance_heartbeat(seconds).await;
        let (method, _) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
        assert_eq!(method, "heartbeat");
    }
    consumer.close().await.unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");
}

#[tokio::test]
async fn cancelled_webhook_close_preserves_in_flight_unregister_for_retry() {
    let (consumer, mut requests) = registered_webhook([Code("0"), Pending, Code("0")]).await;
    tokio::select! {
        result = consumer.close() => panic!("close returned before cancellation: {result:?}"),
        request = timeout(TEST_LIMIT, requests.recv()) => {
            assert_eq!(request.unwrap().unwrap().0, "unsubscribe");
        }
    }
    consumer.close().await.unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");
}

#[tokio::test]
async fn lost_webhook_confirmation_reserves_topic_until_cleanup() {
    let (channel, mut requests) = control_peer([Pending, Code("0"), Code("0")]).await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let item = Subscription::new("orders");
    let result = consumer.subscribe([item.clone()], CALLBACK).await;
    assert!(matches!(result, Err(Error::Timeout(_))));
    assert_eq!(requests.try_recv().unwrap().0, "subscribe");
    let other = "http://127.0.0.1:8080/other";
    let second = consumer.subscribe([item.clone()], other).await;
    let cleanup = consumer.unsubscribe([item], CALLBACK).await;
    assert!(
        matches!(second, Err(Error::Unsupported(_))) && cleanup.is_ok(),
        "conflicting registration: {second:?}, original cleanup: {cleanup:?}"
    );
    let (method, event) = requests.try_recv().unwrap();
    assert_eq!(method, "unsubscribe");
    assert_eq!(attr_as_str(&event.attributes[ProtocolKey::URL]), CALLBACK);
    consumer.close().await.unwrap();
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn cancelled_webhook_registration_blocks_conflicting_url() {
    let (channel, mut requests) = control_peer([Pending, Code("0"), Code("0")]).await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let item = Subscription::new("orders");
    tokio::select! {
        result = consumer.subscribe([item.clone()], CALLBACK) => {
            panic!("subscribe completed before cancellation: {result:?}");
        }
        request = timeout(TEST_LIMIT, requests.recv()) => {
            let (method, event) = request.unwrap().unwrap();
            assert_eq!(method, "subscribe");
            assert_eq!(attr_as_str(&event.attributes[ProtocolKey::URL]), CALLBACK);
        }
    }
    let other = "http://127.0.0.1:8080/other";
    let second = consumer.subscribe([item.clone()], other).await;
    assert!(
        matches!(second, Err(Error::Unsupported(_))),
        "got {second:?}"
    );
    assert!(requests.try_recv().is_err());
    consumer.unsubscribe([item], CALLBACK).await.unwrap();
    let (method, event) = requests.try_recv().unwrap();
    assert_eq!(method, "unsubscribe");
    assert_eq!(attr_as_str(&event.attributes[ProtocolKey::URL]), CALLBACK);
    consumer.close().await.unwrap();
    assert!(requests.try_recv().is_err());
}

async fn expect_webhook_request(
    requests: &mut ControlRequests,
    method: &str,
    expected: &[Subscription],
) {
    let (actual, event) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(actual, method);
    let body = codec::get_text_data(event.data).unwrap();
    if method == "heartbeat" {
        let items: Vec<crate::model::HeartbeatItem> = serde_json::from_str(&body).unwrap();
        assert_eq!(items.len(), expected.len());
        for (item, expected) in items.iter().zip(expected) {
            assert_eq!(item.topic, expected.topic);
            assert_eq!(item.url, CALLBACK);
        }
    } else {
        assert_eq!(attr_as_str(&event.attributes[ProtocolKey::URL]), CALLBACK);
        assert_eq!(
            serde_json::from_str::<Vec<Subscription>>(&body).unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn webhook_replay_and_close_skip_unconfirmed_topics_in_a_mixed_batch() {
    let (consumer, mut requests) = registered_webhook([
        Code("0"),
        Code("17"),
        Code("30"),
        Code("0"),
        Code("18"),
        Code("0"),
        Code("18"),
        Code("0"),
    ])
    .await;
    let orders = [Subscription::new("orders")];
    let returns = [Subscription::new("returns").with_delivery_mode(DeliveryMode::Broadcast)];
    let mixed = [orders[0].clone(), returns[0].clone()];
    assert!(matches!(
        consumer.subscribe(mixed.clone(), CALLBACK).await,
        Err(Error::Server { code: 17, .. })
    ));
    expect_webhook_request(&mut requests, "subscribe", &mixed).await;
    assert!(matches!(
        consumer
            .subscribe([Subscription::new("returns")], CALLBACK)
            .await,
        Err(Error::Unsupported(_))
    ));

    advance_heartbeat(10).await;
    expect_webhook_request(&mut requests, "heartbeat", &orders).await;
    expect_webhook_request(&mut requests, "subscribe", &orders).await;
    assert!(matches!(
        consumer.close().await,
        Err(Error::Server { code: 18, .. })
    ));
    expect_webhook_request(&mut requests, "unsubscribe", &orders).await;
    assert!(matches!(
        consumer.close().await,
        Err(Error::UnconfirmedSubscriptions { topics }) if topics == ["returns"]
    ));
    expect_webhook_request(&mut requests, "unsubscribe", &orders).await;
    assert!(matches!(
        consumer.subscribe(returns.clone(), CALLBACK).await,
        Err(Error::ChannelClosed(_))
    ));
    assert!(matches!(
        consumer.unsubscribe(returns.clone(), CALLBACK).await,
        Err(Error::Server { code: 18, .. })
    ));
    expect_webhook_request(&mut requests, "unsubscribe", &returns).await;
    assert!(matches!(
        consumer.close().await,
        Err(Error::UnconfirmedSubscriptions { topics }) if topics == ["returns"]
    ));
    consumer
        .unsubscribe(returns.clone(), CALLBACK)
        .await
        .unwrap();
    expect_webhook_request(&mut requests, "unsubscribe", &returns).await;
    consumer.close().await.unwrap();
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn webhook_validation_rejection_releases_only_new_reservations() {
    let (channel, mut requests) = control_peer([
        Missing,
        Code("20"),
        Code("0"),
        Code("0"),
        Code("0"),
        Code("0"),
    ])
    .await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let orders = [Subscription::new("orders")];
    let mixed = [orders[0].clone(), Subscription::new("payments")];
    assert!(matches!(
        consumer.subscribe(orders.clone(), CALLBACK).await,
        Err(Error::Protocol { .. })
    ));
    expect_webhook_request(&mut requests, "subscribe", &orders).await;
    assert!(matches!(
        consumer.subscribe(mixed.clone(), CALLBACK).await,
        Err(Error::Server { code: 20, .. })
    ));
    expect_webhook_request(&mut requests, "subscribe", &mixed).await;
    let other = "http://127.0.0.1:8080/other";
    assert!(matches!(
        consumer.subscribe(orders.clone(), other).await,
        Err(Error::Unsupported(_))
    ));
    // Unknown topics must not cause even a partial unregister.
    assert!(matches!(
        consumer.unsubscribe(mixed, CALLBACK).await,
        Err(Error::InvalidArgument(_))
    ));
    consumer.subscribe(orders.clone(), CALLBACK).await.unwrap();
    expect_webhook_request(&mut requests, "subscribe", &orders).await;
    consumer
        .subscribe([Subscription::new("payments")], other)
        .await
        .unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "subscribe");
    consumer.close().await.unwrap();
    assert_eq!(requests.try_recv().unwrap().0, "unsubscribe");
    expect_webhook_request(&mut requests, "unsubscribe", &orders).await;
}

#[tokio::test]
async fn webhook_replay_cannot_revive_timed_out_or_cancelled_removals() {
    let (channel, mut requests) = control_peer([
        Code("0"),
        Pending,
        Pending,
        Code("30"),
        Code("0"),
        Code("0"),
        Code("0"),
    ])
    .await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let first = Subscription::new("a");
    let second = Subscription::new("b");
    let keep = Subscription::new("c");
    let all = [first.clone(), second.clone(), keep.clone()];
    consumer.subscribe(all.clone(), CALLBACK).await.unwrap();
    expect_webhook_request(&mut requests, "subscribe", &all).await;
    assert!(matches!(
        consumer.unsubscribe([first.clone()], CALLBACK).await,
        Err(Error::Timeout(_))
    ));
    expect_webhook_request(&mut requests, "unsubscribe", std::slice::from_ref(&first)).await;
    tokio::select! {
        result = consumer.unsubscribe([second.clone()], CALLBACK) => {
            panic!("unsubscribe completed before cancellation: {result:?}");
        }
        _ = expect_webhook_request(&mut requests, "unsubscribe", std::slice::from_ref(&second)) => {}
    }
    assert!(matches!(
        consumer.subscribe([second.clone()], CALLBACK).await,
        Err(Error::Unsupported(_))
    ));
    advance_heartbeat(10).await;
    expect_webhook_request(&mut requests, "heartbeat", std::slice::from_ref(&keep)).await;
    expect_webhook_request(&mut requests, "subscribe", std::slice::from_ref(&keep)).await;
    consumer
        .unsubscribe([first.clone()], CALLBACK)
        .await
        .unwrap();
    expect_webhook_request(&mut requests, "unsubscribe", &[first]).await;
    consumer.close().await.unwrap();
    expect_webhook_request(&mut requests, "unsubscribe", &[second, keep]).await;
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn uncertain_webhook_removal_blocks_retry_even_if_registration_was_unconfirmed() {
    let (channel, mut requests) = control_peer([
        Pending,
        Pending,
        Pending,
        Code("6"),
        Code("0"),
        Code("0"),
        Code("0"),
        Code("0"),
    ])
    .await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let topics = ["a", "b", "c"].map(Subscription::new);
    assert!(matches!(
        consumer.subscribe(topics.clone(), CALLBACK).await,
        Err(Error::Timeout(_))
    ));
    expect_webhook_request(&mut requests, "subscribe", &topics).await;
    assert!(matches!(
        consumer.unsubscribe([topics[0].clone()], CALLBACK).await,
        Err(Error::Timeout(_))
    ));
    expect_webhook_request(&mut requests, "unsubscribe", &topics[..1]).await;
    tokio::select! {
        result = consumer.unsubscribe([topics[1].clone()], CALLBACK) => {
            panic!("unsubscribe completed before cancellation: {result:?}");
        }
        _ = expect_webhook_request(&mut requests, "unsubscribe", &topics[1..2]) => {}
    }

    // A validation error rules out only this last request. Earlier removals
    // for a and b may still arrive, while c can safely retry registration.
    assert!(matches!(
        consumer.unsubscribe(topics.clone(), CALLBACK).await,
        Err(Error::Server { code: 6, .. })
    ));
    expect_webhook_request(&mut requests, "unsubscribe", &topics).await;
    for topic in &topics[..2] {
        assert!(matches!(
            consumer.subscribe([topic.clone()], CALLBACK).await,
            Err(Error::Unsupported(_))
        ));
    }
    consumer
        .unsubscribe([topics[0].clone()], CALLBACK)
        .await
        .unwrap();
    expect_webhook_request(&mut requests, "unsubscribe", &topics[..1]).await;
    let active = [topics[0].clone(), topics[2].clone()];
    consumer.subscribe(active.clone(), CALLBACK).await.unwrap();
    expect_webhook_request(&mut requests, "subscribe", &active).await;
    assert!(matches!(
        consumer.close().await,
        Err(Error::UnconfirmedSubscriptions { topics }) if topics == ["b"]
    ));
    expect_webhook_request(&mut requests, "unsubscribe", &active).await;
    consumer
        .unsubscribe([topics[1].clone()], CALLBACK)
        .await
        .unwrap();
    expect_webhook_request(&mut requests, "unsubscribe", &topics[1..2]).await;
    consumer.close().await.unwrap();
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn webhook_validation_rejection_restores_only_previously_active_topics() {
    let (channel, mut requests) =
        control_peer([Code("0"), Code("18"), Code("7"), Code("0"), Code("0")]).await;
    let consumer = GrpcWebhookConsumer::new(channel, "consumer").unwrap();
    let topics = [Subscription::new("a"), Subscription::new("b")];
    consumer.subscribe(topics.clone(), CALLBACK).await.unwrap();
    expect_webhook_request(&mut requests, "subscribe", &topics).await;
    assert!(matches!(
        consumer.unsubscribe([topics[0].clone()], CALLBACK).await,
        Err(Error::Server { code: 18, .. })
    ));
    expect_webhook_request(&mut requests, "unsubscribe", &topics[..1]).await;
    assert!(matches!(
        consumer.unsubscribe(topics.clone(), CALLBACK).await,
        Err(Error::Server { code: 7, .. })
    ));
    expect_webhook_request(&mut requests, "unsubscribe", &topics).await;
    advance_heartbeat(10).await;
    expect_webhook_request(&mut requests, "heartbeat", &topics[1..]).await;
    consumer.close().await.unwrap();
    expect_webhook_request(&mut requests, "unsubscribe", &topics).await;
}
