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

//! Real Rust 1.9 and 2.x clients sharing a Runtime. Run via verify.sh.
use std::time::Duration;

use eventmesh::EventMeshMessage;
use legacy::{
    common::ReceiveMessageListener,
    config::EventMeshGrpcClientConfig,
    grpc::{
        grpc_consumer::EventMeshGrpcConsumer, grpc_producer::EventMeshGrpcProducer,
        GrpcEventMeshProducer,
    },
    model::{
        message::EventMeshMessage as LegacyMessage,
        subscription::{SubscriptionItem, SubscriptionMode, SubscriptionType},
    },
};
use tokio::{sync::mpsc, time::timeout};

#[allow(dead_code)]
#[path = "../../tests/e2e/harness.rs"]
mod harness;
#[allow(dead_code)]
#[path = "../../tests/e2e/runtime.rs"]
mod runtime;

const DELIVERY_TIMEOUT: Duration = Duration::from_secs(15);

struct LegacyListener(mpsc::UnboundedSender<LegacyMessage>);

impl ReceiveMessageListener for LegacyListener {
    type Message = LegacyMessage;

    fn handle(&self, message: LegacyMessage) -> legacy::Result<Option<LegacyMessage>> {
        self.0.send(message).expect("receive legacy delivery");
        Ok(None)
    }
}

fn legacy_config() -> EventMeshGrpcClientConfig {
    EventMeshGrpcClientConfig::new()
        .set_server_addr(runtime::host().to_owned())
        .set_env("env".into())
        .set_sys("sys".into())
        .set_idc("idc".into())
        .set_user_name("eventmesh".into())
        .set_password("eventmesh".into())
        .set_producer_group(harness::unique_topic("legacy-pub"))
        .set_consumer_group(harness::unique_topic("legacy-sub"))
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_1_9_to_current_preserves_text_and_ids() {
    assert!(runtime::ensure_runtime());
    let topic = harness::unique_topic("upgrade");
    harness::ensure_topic(&topic).await;
    let (consumer, mut rx) = harness::warm_topic(&topic).await;
    let mut producer = GrpcEventMeshProducer::new(legacy_config());
    let message = LegacyMessage::default()
        .with_topic(&topic)
        .with_content("订单已创建 📦")
        .with_biz_seq_no("s1")
        .with_unique_id("u1");
    producer.publish(message).await.unwrap();
    let received = timeout(DELIVERY_TIMEOUT, rx.recv()).await.unwrap().unwrap();
    assert_eq!(received.topic(), topic);
    assert_eq!(received.content(), "订单已创建 📦");
    assert_eq!(received.biz_seq_no(), Some("s1"));
    assert_eq!(received.unique_id(), Some("u1"));
    consumer.unsubscribe_all().await.unwrap();
    consumer.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn current_to_rust_1_9_preserves_text_and_ids() {
    assert!(runtime::ensure_runtime());
    let topic = harness::unique_topic("rollback");
    harness::ensure_topic(&topic).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut consumer = EventMeshGrpcConsumer::new(legacy_config(), Box::new(LegacyListener(tx)));
    let item = SubscriptionItem::new(
        &topic,
        SubscriptionMode::CLUSTERING,
        SubscriptionType::ASYNC,
    );
    consumer.subscribe(vec![item.clone()]).await.unwrap();
    harness::let_stream_settle().await;
    let message = EventMeshMessage::builder()
        .topic(&topic)
        .content("订单已出库 🚚")
        .biz_seq_no("s2")
        .unique_id("u2")
        .build()
        .unwrap();
    harness::grpc_producer()
        .await
        .publish(message.into())
        .await
        .unwrap();
    let received = timeout(DELIVERY_TIMEOUT, rx.recv()).await.unwrap().unwrap();
    // The old fields were private and had a public serde contract.
    let stored = serde_json::to_value(received).unwrap();
    assert_eq!(stored["topic"], topic);
    assert_eq!(stored["content"], "订单已出库 🚚");
    assert_eq!(stored["bizSeqNo"], "s2");
    assert_eq!(stored["uniqueId"], "u2");
    consumer.unsubscribe(vec![item]).await.unwrap();
}
