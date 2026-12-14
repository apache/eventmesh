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
use crate::{
    DeliveryType, Error, EventMeshMessage, GrpcChannel, GrpcProducer, GrpcStreamConsumer,
    GrpcWebhookConsumer, Message, Subscription,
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
