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

//! E2e: gRPC synchronous request/reply through the v2 facade.

use std::time::{Duration, Instant};

use cloudevents::{AttributesReader, Data, EventBuilder, EventBuilderV10};
use eventmesh::{
    grpc::{GrpcProducer, GrpcStreamConsumer},
    message::{EventMeshMessage, Message},
    subscription::{DeliveryType, Subscription},
    Error, RequestHandler, Result,
};

use crate::harness::{
    ensure_topic, grpc_channel, grpc_consumer_options, grpc_producer, let_stream_settle,
    producer_group, reply_to_ping, unique_topic,
};
use crate::require_runtime;

#[tokio::test(flavor = "multi_thread")]
async fn mixed_stream_routes_notifications_and_requests_on_one_async_topic() {
    require_runtime!();
    let topic = unique_topic("mixed-stream");
    ensure_topic(&topic).await;
    let (notifications, mut received) = tokio::sync::mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open_mixed(
        grpc_channel().await,
        grpc_consumer_options(),
        [Subscription::new(&topic).with_delivery_type(DeliveryType::Async)],
        move |message: Message| {
            let notifications = notifications.clone();
            async move {
                let message = message.into_event_mesh()?;
                match message.content() {
                    "notice" => {
                        notifications.send(message).unwrap();
                        Ok(None)
                    }
                    "ping" => Ok(Some(EventMeshMessage::new(message.topic(), "pong")?.into())),
                    other => panic!("unexpected application payload {other:?}"),
                }
            }
        },
    )
    .await
    .expect("open mixed gRPC stream");
    let_stream_settle().await;

    // Keep one channel and one subscription. A fresh RocketMQ producer that
    // published first can have a cached topic route but no reply channel at
    // the broker yet. A separate producer group initializes its own route.
    let channel = grpc_channel().await;
    let producer = GrpcProducer::new(channel.clone(), producer_group()).unwrap();
    let requester = GrpcProducer::new(channel, producer_group()).unwrap();
    producer
        .publish(EventMeshMessage::new(&topic, "notice").unwrap())
        .await
        .expect("publish notification");
    let notice = tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .expect("timed out waiting for notification")
        .expect("notification handler stopped");
    assert_eq!(notice.content(), "notice");
    let reply = requester
        .request_reply(EventMeshMessage::new(&topic, "ping").unwrap())
        .await
        .expect("request/reply on the same subscription");
    assert_eq!(reply.into_event_mesh().unwrap().content(), "pong");
    consumer.shutdown();
    consumer.join().await.expect("join mixed gRPC consumer");
    assert!(received.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn request_reply_roundtrip() {
    require_runtime!();
    let topic = unique_topic("req-reply");
    ensure_topic(&topic).await;
    let consumer = GrpcStreamConsumer::open_requests(
        grpc_channel().await,
        grpc_consumer_options(),
        [Subscription::new(&topic)],
        reply_to_ping,
    )
    .await
    .expect("open request/reply consumer");
    let_stream_settle().await;

    let reply = grpc_producer()
        .await
        .request_reply(
            EventMeshMessage::new(&topic, "ping")
                .unwrap()
                .with_property("tenant", "alpha")
                .unwrap()
                .with_property("url", "/ping")
                .unwrap(),
        )
        .await
        .expect("gRPC request/reply")
        .into_event_mesh()
        .unwrap();
    assert_eq!(reply.content(), "pong");
    assert_eq!(reply.get_prop("tenant"), None);
    assert_eq!(reply.get_prop("url"), Some("/pong"));
    consumer.shutdown();
    consumer.join().await.expect("join gRPC consumer");
}

#[tokio::test(flavor = "multi_thread")]
async fn request_reply_during_consumer_shutdown() {
    require_runtime!();
    let topic = unique_topic("req-reply-shutdown");
    ensure_topic(&topic).await;
    let (entered, mut started) = tokio::sync::mpsc::channel(1);
    let consumer = GrpcStreamConsumer::open_requests(
        grpc_channel().await,
        grpc_consumer_options(),
        [Subscription::new(&topic)],
        move |message: Message| {
            let (resume, wait) = tokio::sync::oneshot::channel();
            entered.try_send(resume).unwrap();
            async move {
                wait.await.unwrap();
                Ok(EventMeshMessage::new(message.into_event_mesh()?.topic(), "pong")?.into())
            }
        },
    )
    .await
    .unwrap();
    let_stream_settle().await;

    let producer = grpc_producer().await;
    let request = EventMeshMessage::new(topic, "ping").unwrap();
    let shutdown = async {
        let resume = tokio::time::timeout(Duration::from_secs(10), started.recv())
            .await
            .expect("request never reached the handler")
            .unwrap();
        consumer.shutdown();
        resume.send(()).unwrap();
        consumer.join().await.unwrap();
    };
    let (reply, ()) = tokio::join!(producer.request_reply(request), shutdown);
    assert_eq!(reply.unwrap().into_event_mesh().unwrap().content(), "pong");
}

#[tokio::test(flavor = "multi_thread")]
async fn request_reply_preserves_binary_cloud_event_reply_to_native_request() {
    require_runtime!();
    let topic = unique_topic("mixed-reply");
    ensure_topic(&topic).await;
    let consumer = GrpcStreamConsumer::open_requests(
        grpc_channel().await,
        grpc_consumer_options(),
        [Subscription::new(&topic).with_delivery_type(DeliveryType::Sync)],
        |message: Message| async move {
            let request = message.into_event_mesh()?;
            let event = EventBuilderV10::new()
                .id("binary-reply")
                .source("urn:orders")
                .ty("order.created")
                .subject(request.topic())
                .data("application/octet-stream", vec![0u8, 128, 255])
                .build()
                .unwrap();
            Ok(event.into())
        },
    )
    .await
    .unwrap();
    let_stream_settle().await;
    let reply = grpc_producer()
        .await
        .request_reply(EventMeshMessage::new(topic, "ping").unwrap())
        .await
        .unwrap();
    consumer.shutdown();
    consumer.join().await.unwrap();
    let Message::CloudEvent(event) = reply else {
        panic!("expected CloudEvent reply");
    };
    assert_eq!(event.data(), Some(&Data::Binary(vec![0, 128, 255])));
}

#[tokio::test(flavor = "multi_thread")]
async fn cloud_event_business_status_survives_request_reply() {
    require_runtime!();
    let topic = unique_topic("business-status");
    ensure_topic(&topic).await;
    let consumer = GrpcStreamConsumer::open_requests(
        grpc_channel().await,
        grpc_consumer_options(),
        [Subscription::new(&topic).with_delivery_type(DeliveryType::Sync)],
        |message: Message| async move {
            let Message::CloudEvent(request) = message else {
                panic!("expected CloudEvent request")
            };
            assert_eq!(request.extension("statuscode").unwrap().to_string(), "202");
            assert_eq!(
                request.extension("clienttype").unwrap().to_string(),
                "mobile"
            );
            assert_eq!(
                request.extension("bizseqno").unwrap().to_string(),
                "request-seq"
            );
            let reply = EventBuilderV10::new()
                .id("accepted")
                .source("urn:orders")
                .ty("order.accepted")
                .subject(request.subject().unwrap())
                .data("text/plain", "pong")
                .extension("statuscode", "201")
                .extension("seqnum", "reply-seq")
                .build()
                .unwrap();
            Ok(reply.into())
        },
    )
    .await
    .unwrap();
    let_stream_settle().await;
    let request = EventBuilderV10::new()
        .id("request")
        .source("urn:orders")
        .ty("order.request")
        .subject(&topic)
        .data("text/plain", "ping")
        .extension("statuscode", "202")
        .extension("clienttype", "mobile")
        .extension("bizseqno", "request-seq")
        .extension("responsemessage", "processing")
        .build()
        .unwrap();
    let reply = grpc_producer().await.request_reply(request).await.unwrap();
    consumer.shutdown();
    consumer.join().await.unwrap();
    let Message::CloudEvent(reply) = reply else {
        panic!("expected CloudEvent reply")
    };
    assert_eq!(reply.data(), Some(&Data::String("pong".into())));
    assert_eq!(reply.extension("statuscode").unwrap().to_string(), "201");
    assert_eq!(reply.extension("seqnum").unwrap().to_string(), "reply-seq");
    assert!(reply.extension("bizseqno").is_none());
    assert!(reply.extension("responsemessage").is_none());
    assert!(reply.extension("clienttype").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn rejected_reply_is_reported_once_without_redispatch() {
    require_runtime!();
    let topic = unique_topic("rejected-reply");
    ensure_topic(&topic).await;
    let (tx, mut received) = tokio::sync::mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open_requests(
        grpc_channel().await,
        grpc_consumer_options(),
        [Subscription::new(&topic).with_delivery_type(DeliveryType::Sync)],
        move |message: Message| {
            let tx = tx.clone();
            async move {
                let request = message.into_event_mesh()?;
                tx.send(request.content().to_owned()).unwrap();
                // Runtime rejects an empty text reply and echoes it with statuscode=7.
                Ok(EventMeshMessage::new(request.topic(), "")?.into())
            }
        },
    )
    .await
    .unwrap();
    let_stream_settle().await;
    let response = grpc_producer()
        .await
        .request_reply_with_timeout(
            EventMeshMessage::new(topic, "ping").unwrap(),
            Duration::from_secs(3),
        )
        .await;
    assert!(response.is_err());
    let result = tokio::time::timeout(Duration::from_secs(5), consumer.join())
        .await
        .unwrap();
    assert!(
        matches!(result, Err(Error::Server { code: 7, .. })),
        "{result:?}"
    );
    assert_eq!(received.try_recv().unwrap(), "ping");
    assert!(received.try_recv().is_err());
}

/// A replying listener that sleeps before answering, so callers hit their
/// deadline while the reply is still in flight.
struct SlowReplyingListener {
    delay: Duration,
}

impl RequestHandler for SlowReplyingListener {
    async fn handle_request(&self, message: Message) -> Result<Message> {
        let request = message.into_event_mesh()?;
        tokio::time::sleep(self.delay).await;
        Ok(EventMeshMessage::new(request.topic(), "late-pong")?.into())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn request_reply_deadline_times_out() {
    require_runtime!();
    let topic = unique_topic("req-reply-timeout");
    ensure_topic(&topic).await;
    // Concurrent handlers so the follow-up request is not queued behind the
    // still-sleeping first one.
    let consumer = GrpcStreamConsumer::open_requests(
        grpc_channel().await,
        grpc_consumer_options().with_max_concurrent_handlers(4),
        [Subscription::new(&topic).with_delivery_type(DeliveryType::Sync)],
        SlowReplyingListener {
            delay: Duration::from_secs(5),
        },
    )
    .await
    .expect("open slow-reply consumer");
    let_stream_settle().await;

    let producer = grpc_producer().await;
    let timeout = Duration::from_millis(1500);
    let started = Instant::now();
    let error = producer
        .request_reply_with_timeout(request_message(&topic), timeout)
        .await
        .expect_err("request/reply must hit the deadline");
    let elapsed = started.elapsed();
    assert!(
        matches!(error, Error::Timeout(actual) if actual == timeout),
        "expected Error::Timeout({timeout:?}), got {error:?}"
    );
    assert!(
        elapsed >= timeout,
        "deadline cannot fire before {timeout:?}, fired at {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "deadline fired suspiciously late: {elapsed:?}"
    );

    // The cancelled HTTP/2 stream must not poison the shared channel: a
    // follow-up request on the same producer still gets its (late) reply.
    let reply = producer
        .request_reply_with_timeout(request_message(&topic), Duration::from_secs(15))
        .await
        .expect("request/reply after a timed-out call");
    match reply {
        Message::EventMesh(message) => assert_eq!(message.content(), "late-pong"),
        #[cfg(feature = "cloud_events")]
        other => panic!("expected native reply, got {other:?}"),
    }
    consumer.shutdown();
    consumer.join().await.expect("join gRPC consumer");
}

/// The server-side reply wait is bounded by the message TTL (the SDK defaults
/// it to 4s), so the late replies in the deadline test need a longer one.
fn request_message(topic: &str) -> EventMeshMessage {
    EventMeshMessage::new(topic, "ping")
        .expect("build request message")
        .with_ttl_millis(15_000)
}
