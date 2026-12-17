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

//! E2e: gRPC producer operations through the v2 facade.

use eventmesh::EventMeshMessage;

use crate::harness::{ensure_topic, grpc_producer, unique_topic, warm_topic};
use crate::require_runtime;
use std::time::Duration;

async fn receive(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<EventMeshMessage>,
) -> EventMeshMessage {
    tokio::time::timeout(Duration::from_secs(10), receiver.recv())
        .await
        .expect("timed out waiting for gRPC delivery")
        .expect("handler channel closed")
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_single() {
    require_runtime!();
    let topic = unique_topic("pub-single");
    ensure_topic(&topic).await;
    let (_consumer, mut receiver) = warm_topic(&topic).await;

    let receipt = grpc_producer()
        .await
        .publish(
            EventMeshMessage::new(&topic, "hello from rust e2e")
                .unwrap()
                .with_ttl_millis(2_147_483_648)
                .with_biz_seq_no(" ")
                .with_unique_id(" "),
        )
        .await
        .expect("publish");
    assert!(receipt.server_time_millis.is_some_and(|time| time > 0));
    let delivery = receive(&mut receiver).await;
    assert_eq!(delivery.content(), "hello from rust e2e");
    assert_eq!(delivery.ttl_millis(), Some(2_147_483_648));
    assert!(delivery
        .biz_seq_no()
        .is_some_and(|id| !id.trim().is_empty()));
    assert!(delivery.unique_id().is_some_and(|id| !id.trim().is_empty()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_caller_selects_whether_to_forward_the_rocketmq_id() {
    require_runtime!();
    let topic = unique_topic("forward");
    ensure_topic(&topic).await;
    let (consumer, mut receiver) = warm_topic(&topic).await;
    let producer = grpc_producer().await;
    let original = EventMeshMessage::new(&topic, "forward me")
        .unwrap()
        .with_unique_id("order-42")
        .with_property("tenant", "sales")
        .unwrap();
    let mut outgoing = original;
    let mut client_message_ids = Vec::new();
    for attempt in 0..3 {
        if attempt == 2 {
            // Forward once unchanged, then keep just the application's property.
            outgoing.retain_properties(|key, _| key == "tenant");
        }
        producer.publish(outgoing).await.unwrap();
        outgoing = receive(&mut receiver).await;
        assert_eq!(outgoing.unique_id(), Some("order-42"));
        assert_eq!(outgoing.get_prop("tenant"), Some("sales"));
        let id = outgoing
            .get_prop("uniq99key")
            .expect("RocketMQ client message ID");
        client_message_ids.push(id.to_owned());
    }
    assert_eq!(client_message_ids[0], client_message_ids[1]);
    assert_ne!(client_message_ids[1], client_message_ids[2]);
    consumer.shutdown();
    consumer.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_batch() {
    require_runtime!();
    let topic = unique_topic("pub-batch");
    ensure_topic(&topic).await;
    let (_consumer, mut receiver) = warm_topic(&topic).await;

    let messages = (0..3)
        .map(|index| EventMeshMessage::new(&topic, format!("batch message #{index}")).unwrap());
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
    assert_eq!(
        contents,
        ["batch message #0", "batch message #1", "batch message #2"]
    );
}
