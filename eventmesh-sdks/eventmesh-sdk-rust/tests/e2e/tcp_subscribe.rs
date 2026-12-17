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

//! E2e: TCP subscriptions through the v2 facade.

use std::time::Duration;

use eventmesh::EventMeshMessage;

use crate::harness::{
    ensure_topic, grpc_producer, serialize_tcp_e2e, tcp_producer, tcp_warm_topic, unique_topic,
    wait_for_tcp_topic_listener, warm_topic,
};
use crate::require_runtime;

async fn receive(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<EventMeshMessage>,
) -> EventMeshMessage {
    tokio::time::timeout(Duration::from_secs(10), receiver.recv())
        .await
        .expect("timed out waiting for delivery")
        .expect("handler channel closed")
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_subscribe_and_receive() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-sub-recv");
    ensure_topic(&topic).await;
    let (consumer, mut receiver) = tcp_warm_topic(&topic).await;
    let producer = tcp_producer().await;
    wait_for_tcp_topic_listener(&topic, true).await;

    producer
        .publish(
            EventMeshMessage::new(&topic, "delivered-via-tcp")
                .unwrap()
                .with_biz_seq_no("order-42")
                .with_unique_id("created-42")
                .with_property("tenant", "west")
                .unwrap(),
        )
        .await
        .expect("TCP publish");
    let received = receive(&mut receiver).await;
    assert_eq!(received.content(), "delivered-via-tcp");
    assert_eq!(received.topic(), topic.as_str());

    producer.shutdown();
    producer.join().await.expect("join TCP producer");
    consumer.shutdown();
    consumer.join().await.expect("join TCP consumer");

    // Migrate a TCP record through the application. Runtime uses the stored
    // protocol descriptor when converting a record for direct delivery.
    let destination = unique_topic("grpc-from-tcp");
    ensure_topic(&destination).await;
    let (stream, mut forwarded) = warm_topic(&destination).await;
    let mut outgoing = received.retarget(&destination).unwrap();
    outgoing.retain_properties(|key, _| key == "tenant");
    grpc_producer()
        .await
        .publish(outgoing)
        .await
        .expect("republish the TCP delivery over gRPC");
    let migrated = receive(&mut forwarded).await;
    assert_eq!(migrated.topic(), destination);
    assert_eq!(migrated.content(), "delivered-via-tcp");
    assert_eq!(migrated.biz_seq_no(), Some("order-42"));
    assert_eq!(migrated.unique_id(), Some("created-42"));
    assert_eq!(migrated.get_prop("tenant"), Some("west"));
    stream.shutdown();
    stream.join().await.expect("join gRPC consumer");
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_unsubscribe_stops_delivery() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-sub-unsub");
    ensure_topic(&topic).await;
    let (consumer, mut receiver) = tcp_warm_topic(&topic).await;
    let producer = tcp_producer().await;
    wait_for_tcp_topic_listener(&topic, true).await;

    producer
        .publish(EventMeshMessage::new(&topic, "before-unsub").unwrap())
        .await
        .expect("publish before unsubscribe");
    let _ = receive(&mut receiver).await;
    consumer.unsubscribe_all().await.expect("TCP unsubscribe");
    consumer
        .drain()
        .await
        .expect("finish pre-unsubscribe deliveries");
    wait_for_tcp_topic_listener(&topic, false).await;

    producer
        .publish(EventMeshMessage::new(&topic, "after-unsub").unwrap())
        .await
        .expect("TCP publish after unsubscribe");
    assert!(
        matches!(
            tokio::time::timeout(Duration::from_secs(3), receiver.recv()).await,
            Err(_) | Ok(None)
        ),
        "TCP delivery leaked after unsubscribe"
    );

    producer.shutdown();
    producer.join().await.expect("join TCP producer");
    consumer.shutdown();
    consumer.join().await.expect("join TCP consumer");
}
