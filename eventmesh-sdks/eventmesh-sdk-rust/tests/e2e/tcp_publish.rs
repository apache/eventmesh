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

//! E2e: TCP producer operations through the v2 facade.

use eventmesh::{
    config::{Credentials, Endpoint, ReconnectPolicy, TcpConfig},
    message::{EventMeshMessage, Message},
    subscription::{DeliveryMode, Subscription},
    TcpClient,
};

use crate::harness::{
    consumer_options, ensure_topic, let_tcp_subscription_settle, producer_options,
    serialize_tcp_e2e, tcp_client, tcp_producer, tcp_warm_topic, unique_topic, CollectingListener,
};
use crate::require_runtime;
use crate::runtime::{host, TCP_PORT};
use std::{collections::BTreeSet, sync::Arc, time::Duration};

async fn receive(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<EventMeshMessage>,
) -> EventMeshMessage {
    tokio::time::timeout(Duration::from_secs(10), receiver.recv())
        .await
        .expect("timed out waiting for TCP delivery")
        .expect("handler channel closed")
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_publish_single() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-pub-single");
    ensure_topic(&topic).await;
    let (_consumer, mut receiver) = tcp_warm_topic(&topic).await;

    let producer = tcp_producer().await;
    let receipt = producer
        .publish(Message::from(
            EventMeshMessage::new(&topic, "hello from rust TCP e2e")
                .unwrap()
                .with_property("msgtype", "persistent")
                .unwrap(),
        ))
        .await
        .expect("TCP publish");
    assert_eq!(receipt.code, 0, "TCP publish should succeed: {receipt:?}");
    let received = receive(&mut receiver).await;
    assert_eq!(received.content(), "hello from rust TCP e2e");
    assert_eq!(
        received.delivery_context().unwrap().attribute("msgtype"),
        Some("persistent")
    );
    producer.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_serialized_publish_acknowledges_concurrent_callers() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-serial");
    ensure_topic(&topic).await;
    let (consumer, mut receiver) = tcp_warm_topic(&topic).await;
    let client = TcpClient::new(
        TcpConfig::new(Endpoint::new(host(), TCP_PORT).unwrap())
            .with_credentials(Credentials::new().with_basic("eventmesh", "eventmesh"))
            .with_serialized_publish(true),
    )
    .unwrap();
    let producer = Arc::new(client.producer(producer_options()).await.unwrap());
    let mut pending = tokio::task::JoinSet::new();
    let expected: BTreeSet<_> = (0..8).map(|i| format!("order-{i}")).collect();
    for id in &expected {
        let message = EventMeshMessage::new(&topic, id).unwrap();
        let producer = producer.clone();
        pending.spawn(async move { producer.publish(message.into()).await });
    }
    while let Some(result) = pending.join_next().await {
        assert_eq!(result.unwrap().unwrap().code, 0);
    }
    let mut delivered = BTreeSet::new();
    for _ in &expected {
        delivered.insert(receive(&mut receiver).await.content().to_owned());
    }
    assert_eq!(delivered, expected);
    producer.shutdown().await;
    producer.join().await.unwrap();
    consumer.shutdown();
    consumer.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_broadcast_300() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-broadcast-acks");
    ensure_topic(&topic).await;
    let client = TcpClient::new(
        TcpConfig::new(Endpoint::new(host(), TCP_PORT).unwrap())
            .with_credentials(Credentials::new().with_basic("eventmesh", "eventmesh"))
            .with_reconnect(ReconnectPolicy::default().with_enabled(false)),
    )
    .unwrap();
    let producer = client
        .producer(producer_options())
        .await
        .expect("open TCP producer without reconnect");
    let message = EventMeshMessage::new(topic, "broadcast").unwrap();
    // Runtime sends an ACK for each broadcast. Pace the writes to give the
    // driver time to read more ACKs than its 256-slot push queue could hold.
    for index in 1..=300 {
        producer
            .broadcast(message.clone().into())
            .await
            .unwrap_or_else(|error| panic!("broadcast #{index} failed: {error}"));
        tokio::time::sleep(Duration::from_millis(12)).await;
    }
    // A normal publish waits for its own ACK on the same connection.
    let receipt = producer
        .publish(message.into())
        .await
        .expect("publish after 300 broadcasts");
    assert_eq!(receipt.code, 0);
    producer.shutdown().await;
    producer.join().await.expect("join TCP producer");
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_broadcast() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-broadcast");
    ensure_topic(&topic).await;
    let producer = tcp_producer().await;
    let receipt = producer
        .publish(Message::from(
            EventMeshMessage::new(&topic, "warm TCP broadcast topic").unwrap(),
        ))
        .await
        .expect("warm TCP broadcast topic");
    assert_eq!(receipt.code, 0, "warm publish should succeed: {receipt:?}");

    let (listener, mut receiver) = CollectingListener::new();
    let consumer = tcp_client()
        .consumer(consumer_options(), listener)
        .await
        .expect("open TCP broadcast consumer");
    consumer
        .subscribe(Subscription::new(&topic).with_delivery_mode(DeliveryMode::Broadcast))
        .await
        .expect("subscribe TCP broadcast consumer");
    let_tcp_subscription_settle().await;

    producer
        .broadcast(Message::from(
            EventMeshMessage::new(&topic, "broadcast from rust TCP e2e").unwrap(),
        ))
        .await
        .expect("TCP broadcast");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(35), receiver.recv())
            .await
            .expect("timed out waiting for TCP broadcast delivery")
            .expect("broadcast handler channel closed")
            .content(),
        "broadcast from rust TCP e2e"
    );
    producer.shutdown().await;
    consumer.shutdown();
    consumer.join().await.expect("join TCP consumer");
}
