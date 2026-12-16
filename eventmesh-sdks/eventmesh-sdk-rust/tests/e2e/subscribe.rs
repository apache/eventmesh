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

//! E2e: gRPC stream subscriptions through the v2 facade.

use std::time::Duration;

use eventmesh::{
    config::GrpcConsumerOptions,
    message::{EventMeshMessage, Message},
    subscription::Subscription,
    DeliveryMode, Error, GrpcStreamConsumer,
};

use crate::harness::{
    ensure_topic, grpc_channel, grpc_producer, let_stream_settle, unique_topic,
    wait_for_client_group, warm_topic, warm_topic_as, CollectingListener,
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

async fn expect_clean_shutdown(consumer: &GrpcStreamConsumer) {
    tokio::time::timeout(Duration::from_secs(10), consumer.join())
        .await
        .expect("stream did not stop")
        .expect("local unsubscribe ends cleanly");
}

#[tokio::test(flavor = "multi_thread")]
async fn subscribe_and_receive() {
    require_runtime!();
    let topic = unique_topic("sub-recv");
    ensure_topic(&topic).await;
    let (_consumer, mut receiver) = warm_topic(&topic).await;

    grpc_producer()
        .await
        .publish(Message::from(
            EventMeshMessage::new(&topic, "delivered-payload").unwrap(),
        ))
        .await
        .expect("publish");
    let received = receive(&mut receiver).await;
    assert_eq!(received.content(), "delivered-payload");
    assert_eq!(received.topic(), topic.as_str());
    for key in ["passwd", "token"] {
        assert_eq!(received.delivery_context().unwrap().attribute(key), None);
        assert_eq!(received.get_prop(key), None);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn subscribe_batch_receive() {
    require_runtime!();
    let topic = unique_topic("sub-batch");
    ensure_topic(&topic).await;
    let (_consumer, mut receiver) = warm_topic(&topic).await;

    let messages = (0..3)
        .map(|index| Message::from(EventMeshMessage::new(&topic, format!("m{index}")).unwrap()))
        .collect();
    grpc_producer()
        .await
        .publish_batch(messages)
        .await
        .expect("batch publish");

    let mut contents = Vec::new();
    for _ in 0..3 {
        contents.push(receive(&mut receiver).await.content().to_owned());
    }
    contents.sort();
    assert_eq!(contents, ["m0", "m1", "m2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn unsubscribe_stops_delivery() {
    require_runtime!();
    let topic = unique_topic("sub-unsub");
    let consumer_group = unique_topic("consumer-group");
    ensure_topic(&topic).await;
    let (consumer, mut receiver) = warm_topic_as(&topic, consumer_group.clone()).await;
    let producer = grpc_producer().await;
    wait_for_client_group("grpc", &consumer_group, true).await;

    producer
        .publish(Message::from(
            EventMeshMessage::new(&topic, "before-unsub").unwrap(),
        ))
        .await
        .expect("publish before unsubscribe");
    let _ = receive(&mut receiver).await;

    consumer
        .unsubscribe(Subscription::new(&topic))
        .await
        .expect("unsubscribe");
    expect_clean_shutdown(&consumer).await;
    wait_for_client_group("grpc", &consumer_group, false).await;

    producer
        .publish(Message::from(
            EventMeshMessage::new(&topic, "after-unsub").unwrap(),
        ))
        .await
        .expect("publish after unsubscribe");
    assert!(
        matches!(
            tokio::time::timeout(Duration::from_secs(3), receiver.recv()).await,
            Err(_) | Ok(None)
        ),
        "delivery leaked after unsubscribe"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_group_peer_either_keeps_receiving_or_reports_remote_eof() {
    require_runtime!();
    let topic = unique_topic("grpc-peer");
    let group = unique_topic("grpc-peer-group");
    ensure_topic(&topic).await;
    let open = || async {
        // Each harness channel advertises a distinct IP to Runtime.
        let (listener, rx) = CollectingListener::new();
        let consumer = GrpcStreamConsumer::open(
            grpc_channel().await,
            GrpcConsumerOptions::new(&group),
            [Subscription::new(&topic).with_delivery_mode(DeliveryMode::Broadcast)],
            listener,
        )
        .await
        .unwrap();
        (consumer, rx)
    };
    let (first, mut first_rx) = open().await;
    let (peer, mut peer_rx) = open().await;
    let_stream_settle().await;
    let producer = grpc_producer().await;
    producer
        .publish(EventMeshMessage::new(&topic, "before").unwrap().into())
        .await
        .unwrap();
    assert_eq!(receive(&mut first_rx).await.content(), "before");
    assert_eq!(receive(&mut peer_rx).await.content(), "before");
    first.unsubscribe_all().await.unwrap();
    expect_clean_shutdown(&first).await;

    match tokio::time::timeout(Duration::from_secs(3), peer.join()).await {
        // Runtime 1.12 completes all matching emitters in the group.
        Ok(Err(Error::ChannelClosed(_))) => {}
        Ok(other) => panic!("unexpected peer termination: {other:?}"),
        // Newer Runtimes match the unsubscribing IP and PID.
        Err(_) => {
            producer
                .publish(EventMeshMessage::new(&topic, "after").unwrap().into())
                .await
                .unwrap();
            assert_eq!(receive(&mut peer_rx).await.content(), "after");
            peer.unsubscribe_all().await.unwrap();
            expect_clean_shutdown(&peer).await;
        }
    }
    wait_for_client_group("grpc", &group, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_rejects_partial_unsubscribe_and_can_remove_all_topics() {
    require_runtime!();
    let first = unique_topic("grpc-first");
    let second = unique_topic("grpc-second");
    ensure_topic(&first).await;
    ensure_topic(&second).await;
    let (listener, mut rx) = CollectingListener::new();
    let group = unique_topic("grpc-multi-group");
    let channel = grpc_channel().await;
    let consumer = GrpcStreamConsumer::open(
        channel.clone(),
        GrpcConsumerOptions::new(&group),
        [Subscription::new(&first), Subscription::new(&second)],
        listener,
    )
    .await
    .unwrap();
    let_stream_settle().await;
    // A second stream would replace the first topic's emitter in Runtime.
    let duplicate = GrpcStreamConsumer::open(
        channel,
        GrpcConsumerOptions::new(&group),
        [Subscription::new(&first)],
        CollectingListener::new().0,
    )
    .await;
    assert!(matches!(duplicate, Err(Error::Unsupported(_))));
    let producer = grpc_producer().await;
    for topic in [&first, &second] {
        producer
            .publish(Message::from(
                EventMeshMessage::new(topic, "before").unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(receive(&mut rx).await.topic(), topic);
    }
    assert!(matches!(
        consumer.unsubscribe(Subscription::new(&first)).await,
        Err(Error::Unsupported(_))
    ));
    for topic in [&first, &second] {
        producer
            .publish(Message::from(
                EventMeshMessage::new(topic, "after").unwrap(),
            ))
            .await
            .unwrap();
        let received = receive(&mut rx).await;
        assert_eq!(received.topic(), topic);
        assert_eq!(received.content(), "after");
    }
    wait_for_client_group("grpc", &group, true).await;
    consumer.unsubscribe_all().await.unwrap();
    wait_for_client_group("grpc", &group, false).await;
    expect_clean_shutdown(&consumer).await;
    assert!(matches!(
        consumer.subscribe(Subscription::new(&first)).await,
        Err(Error::ChannelClosed(_))
    ));
}
