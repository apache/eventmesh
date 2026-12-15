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
use crate::config::{
    ClientOptions, ConsumerOptions, Endpoint, GrpcConfig, GrpcConsumerOptions, ProducerOptions,
};
use crate::proto_gen::{attr_as_str, attr_str, PbCloudEvent};
use crate::{
    DeliveryMode, DeliveryType, Error, EventMeshMessage, GrpcChannel, GrpcProducer,
    GrpcStreamConsumer, GrpcWebhookConsumer, Message, Subscription,
};

const DEADLINE: Duration = Duration::from_millis(250);
const TEST_LIMIT: Duration = Duration::from_secs(3);

fn config(port: u16) -> GrpcConfig {
    GrpcConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
        .with_options(ClientOptions::default().with_request_timeout(DEADLINE))
}

fn delivery(content: &str, with_sequence: bool) -> Vec<u8> {
    let message = EventMeshMessage::new("orders", content).unwrap();
    let mut event = codec::from_event_mesh_message(&message, &config(10205), "producer").unwrap();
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

async fn peer(deliveries: Vec<u8>, finish: bool) -> GrpcChannel {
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
async fn unary_deadline_includes_waiting_for_the_body_after_headers() {
    let producer = GrpcProducer::new(
        peer(Vec::new(), false).await,
        ProducerOptions::new("producer"),
    )
    .unwrap();
    let operation = producer.publish(EventMeshMessage::new("orders", "order").unwrap().into());
    let result = timeout(TEST_LIMIT, operation).await.unwrap();
    assert!(matches!(result, Err(Error::Timeout(value)) if value == DEADLINE));
}

#[tokio::test]
async fn unencodable_grpc_deadlines_fail_locally() {
    let config = config(10205);
    for timeout in [Duration::from_secs(100_000_000 * 3600), Duration::MAX] {
        let invalid = config
            .clone()
            .with_options(ClientOptions::default().with_request_timeout(timeout));
        assert!(matches!(
            GrpcChannel::connect(invalid).await,
            Err(Error::Config(_))
        ));

        let producer = GrpcProducer::new(
            GrpcChannel::connect_lazy(config.clone()).unwrap(),
            ProducerOptions::new("producer"),
        )
        .unwrap();
        let message = EventMeshMessage::new("orders", "order").unwrap();
        assert!(matches!(
            producer
                .request_reply_with_timeout(message.into(), timeout)
                .await,
            Err(Error::InvalidArgument(_))
        ));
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
    let producer =
        GrpcProducer::new(peer(reply, true).await, ProducerOptions::new("producer")).unwrap();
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
        codec::from_cloudevent(&request, &config(10205), "producer").unwrap();
        assert!(matches!(
            producer.request_reply(request.into()).await,
            Err(Error::InvalidMessage(reason)) if reason.contains("ttl")
        ));
    }
    let accepted = event(ExtensionValue::Integer(i64::from(i32::MAX)));
    producer.request_reply(accepted.into()).await.unwrap();
}

#[tokio::test]
async fn request_reply_distinguishes_missing_invalid_and_rejected_status() {
    let message = EventMeshMessage::new("orders", "payload").unwrap();
    let config = config(10205);
    for status in [None, Some("0"), Some("17"), Some("bad"), Some("4294967296")] {
        let mut reply = codec::from_event_mesh_message(&message, &config, "group").unwrap();
        if let Some(value) = status {
            reply.attributes.insert(
                ProtocolKey::GRPC_RESPONSE_CODE.into(),
                crate::proto_gen::attr_str(value),
            );
        }
        let producer =
            GrpcProducer::new(peer(frame(&reply), true).await, ProducerOptions::new("p")).unwrap();
        let result = producer.request_reply(message.clone().into()).await;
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
    let mut wire = codec::from_cloudevent(&event, &config(10205), "producer").unwrap();
    // Java SubStreamHandler overrides the label without changing textData.
    codec::mark_as_reply(&mut wire);
    wire.attributes
        .insert("datacontenttype".into(), attr_str("application/json"));
    let producer =
        GrpcProducer::new(peer(frame(&wire), true).await, ProducerOptions::new("p")).unwrap();
    let reply = producer
        .request_reply(EventMeshMessage::new("orders", "ping").unwrap().into())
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
    // The same frame on the responder's stream indicates a rejected reply.
    assert!(matches!(
        codec::decode_stream_frame(&wire),
        Err(Error::Server { code: 201, .. })
    ));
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
            async { Ok(None) }
        },
    )
    .await
    .unwrap();
    timeout(TEST_LIMIT, consumer.join()).await.unwrap().unwrap();
    let request = rx.try_recv().unwrap().into_event_mesh().unwrap();
    assert_eq!(request.content(), "order");
    assert!(request.unique_id().is_some());
    assert!(request.biz_seq_no().is_none());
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
    let consumer = GrpcStreamConsumer::open(
        peer(frames, false).await,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders").with_delivery_type(DeliveryType::Sync)],
        |_: Message| async {
            Ok(Some(
                EventMeshMessage::new("orders", "x".repeat(65536))?.into(),
            ))
        },
    )
    .await
    .unwrap();
    // The peer never reads the request, so the reply channel eventually fills.
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Timeout(value)) if value == DEADLINE));
}

#[tokio::test]
async fn webhook_rejects_sync_before_opening_a_registration_rpc() {
    let consumer = GrpcWebhookConsumer::new(
        GrpcChannel::connect_lazy(config(10205)).unwrap(),
        ConsumerOptions::new("consumer"),
    )
    .await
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

#[tokio::test]
async fn stream_rejects_unknown_and_partial_unsubscribe_before_rpc() {
    let consumer = GrpcStreamConsumer::open(
        peer(Vec::new(), false).await,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders"), Subscription::new("payments")],
        |_: Message| async { Ok(None) },
    )
    .await
    .unwrap();

    assert!(matches!(
        consumer.unsubscribe(Subscription::new("missing")).await,
        Err(Error::InvalidArgument(_))
    ));
    for topic in ["orders", "payments"] {
        assert!(matches!(
            consumer.unsubscribe(Subscription::new(topic)).await,
            Err(Error::Unsupported(_))
        ));
    }
    consumer.shutdown();
    timeout(TEST_LIMIT, consumer.join()).await.unwrap().unwrap();
}

const CALLBACK: &str = "http://127.0.0.1:8080/webhook";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlReply {
    Code(&'static str),
    Missing,
    Pending,
}

use ControlReply::{Code, Missing, Pending};

type ControlRequests = mpsc::UnboundedReceiver<(String, PbCloudEvent)>;

// A successful unary gRPC response can still carry a Runtime rejection.
// Capture the requested method and message to check replay and cleanup.
async fn control_peer<const N: usize>(codes: [ControlReply; N]) -> (GrpcChannel, ControlRequests) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut connection = h2::server::handshake(socket).await.unwrap();
        let mut codes = codes.into_iter();
        while let Some(Ok((request, mut respond))) = connection.accept().await {
            let method = request.uri().path().rsplit('/').next().unwrap().to_owned();
            let tx = tx.clone();
            let headers = http::Response::builder()
                .header("content-type", "application/grpc")
                .body(())
                .unwrap();
            let mut body = request.into_body();
            if method == "subscribeStream" {
                let stream = respond.send_response(headers, false).unwrap();
                tokio::spawn(async move {
                    let _stream = stream;
                    // A DATA chunk may contain any number of gRPC messages.
                    let mut data = Vec::new();
                    while let Some(Ok(chunk)) = body.data().await {
                        data.extend_from_slice(&chunk);
                        while data.len() >= 5 {
                            let end =
                                5 + u32::from_be_bytes(data[1..5].try_into().unwrap()) as usize;
                            if data.len() < end {
                                break;
                            }
                            let event = PbCloudEvent::decode(&data[5..end]).unwrap();
                            tx.send((method.clone(), event)).unwrap();
                            data.drain(..end);
                        }
                    }
                });
                continue;
            }
            let code = codes.next().expect("unexpected control RPC");
            tokio::spawn(async move {
                let mut data = Vec::new();
                while let Some(chunk) = body.data().await {
                    data.extend_from_slice(&chunk.unwrap());
                }
                let event = PbCloudEvent::decode(&data[5..]).unwrap();
                tx.send((method, event)).unwrap();
                let mut response = PbCloudEvent::default();
                if code == Pending {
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
    let consumer = GrpcWebhookConsumer::new(channel, ConsumerOptions::new("consumer"))
        .await
        .unwrap();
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
async fn webhook_replay_rejection_matches_initial_rejection() {
    let (channel, mut requests) =
        control_peer([Code("17"), Code("0"), Code("30"), Code("17")]).await;
    let consumer = GrpcWebhookConsumer::new(channel, ConsumerOptions::new("consumer"))
        .await
        .unwrap();
    let subscribe = || consumer.subscribe([Subscription::new("orders")], CALLBACK);
    assert!(matches!(
        subscribe().await,
        Err(Error::Server { code: 17, .. })
    ));
    subscribe().await.unwrap();
    advance_heartbeat(10).await;
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Server { code: 17, .. })));
    for method in ["subscribe", "subscribe", "heartbeat", "subscribe"] {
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
    let consumer = GrpcWebhookConsumer::new(channel, ConsumerOptions::new("consumer"))
        .await
        .unwrap();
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
async fn stream_rejects_conflicting_modes_before_sending() {
    let orders = Subscription::new("orders");
    let changed = orders.clone().with_delivery_mode(DeliveryMode::Broadcast);
    let channel = GrpcChannel::connect_lazy(config(10205)).unwrap();
    assert!(matches!(
        GrpcStreamConsumer::open(
            channel,
            GrpcConsumerOptions::new("consumer"),
            [orders.clone(), changed.clone()],
            |_: Message| async { Ok(None) }
        )
        .await,
        Err(Error::InvalidArgument(_))
    ));
    let consumer = GrpcStreamConsumer::open(
        peer(Vec::new(), false).await,
        GrpcConsumerOptions::new("consumer"),
        [orders],
        |_: Message| async { Ok(None) },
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
    let consumer = GrpcWebhookConsumer::new(channel, ConsumerOptions::new("consumer"))
        .await
        .unwrap();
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
            serde_json::from_str(&codec::get_text_data(&event)).unwrap();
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
    let consumer = GrpcWebhookConsumer::new(channel, ConsumerOptions::new("consumer"))
        .await
        .unwrap();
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
            serde_json::from_str::<Vec<Subscription>>(&codec::get_text_data(&event)).unwrap(),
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
    let (channel, mut requests) = control_peer([Code("30"), Code("17")]).await;
    let consumer = GrpcStreamConsumer::open(
        channel,
        GrpcConsumerOptions::new("consumer"),
        [Subscription::new("orders")],
        |_: Message| async { Ok(None) },
    )
    .await
    .unwrap();
    let (method, initial) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(method, "subscribeStream");
    advance_heartbeat(10).await;
    let (method, heartbeat) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(method, "heartbeat");
    let items: serde_json::Value = serde_json::from_str(&codec::get_text_data(&heartbeat)).unwrap();
    assert_eq!(items[0]["url"], crate::common::constants::SDK_STREAM_URL);
    let (method, replay) = timeout(TEST_LIMIT, requests.recv()).await.unwrap().unwrap();
    assert_eq!(method, "subscribeStream");
    assert_eq!(
        codec::get_text_data(&initial),
        codec::get_text_data(&replay)
    );
    assert!(!replay.attributes.contains_key(ProtocolKey::URL));
    advance_heartbeat(30).await;
    let result = timeout(TEST_LIMIT, consumer.join()).await.unwrap();
    assert!(matches!(result, Err(Error::Server { code: 17, .. })));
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
