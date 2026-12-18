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

//! 让真实的 Rust 1.9 客户端和当前 2.x 客户端共用同一个 Runtime 做互通验证。通过 verify.sh 运行。
use std::time::Duration;

use cloudevents::{Data, EventBuilder, EventBuilderV10};
use eventmesh::{Error, EventMeshMessage, GrpcStreamConsumer, Message};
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
use prost::Message as _;
use prost_types::Any;
use tokio::{sync::mpsc, time::timeout};

#[allow(dead_code)]
#[path = "../../tests/e2e/harness.rs"]
mod harness;
#[allow(dead_code)]
#[path = "../../tests/e2e/runtime/mod.rs"]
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
    let message = EventMeshMessage::new(&topic, "订单已出库 🚚")
        .unwrap()
        .with_biz_seq_no("s2")
        .with_unique_id("u2");
    harness::grpc_producer()
        .await
        .publish(message)
        .await
        .unwrap();
    let received = timeout(DELIVERY_TIMEOUT, rx.recv()).await.unwrap().unwrap();
    // 旧版字段都是私有的，但对外暴露了 serde 序列化契约。
    let stored = serde_json::to_value(received).unwrap();
    assert_eq!(stored["topic"], topic);
    assert_eq!(stored["content"], "订单已出库 🚚");
    assert_eq!(stored["bizSeqNo"], "s2");
    assert_eq!(stored["uniqueId"], "u2");
    consumer.unsubscribe(vec![item]).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_1_9_native_protobuf_is_not_a_text_rolling_upgrade() {
    assert!(runtime::ensure_runtime());
    let topic = harness::unique_topic("legacy-protobuf");
    harness::ensure_topic(&topic).await;
    let (consumer, mut rx) = harness::warm_topic(&topic).await;
    let mut producer = GrpcEventMeshProducer::new(legacy_config());
    let legacy = |size, id: &str| {
        LegacyMessage::default()
            .with_topic(&topic)
            .with_content("A".repeat(size))
            .with_biz_seq_no(id)
            .with_unique_id(id)
            .add_prop("datacontenttype".into(), "application/protobuf".into())
    };

    // 1.9 会把字符串直接塞进 Any.value；而 2.x 原生解码会把整个 Protobuf 字节（含字段 tag 和长度前缀）
    // 当作正文，即便整段数据恰好是合法的 UTF-8，读出来的内容也已经变了。
    producer.publish(legacy(5, "short")).await.unwrap();
    let received = timeout(DELIVERY_TIMEOUT, rx.recv()).await.unwrap().unwrap();
    assert_eq!(received.data_content_type(), Some("application/protobuf"));
    assert_eq!(received.content().as_bytes(), b"\x12\x05AAAAA");

    // 长度 128 的 varint 编码是 0x80 0x01，不是合法 UTF-8，原生 gRPC 流会直接拒绝解码。
    producer.publish(legacy(128, "long")).await.unwrap();
    let result = timeout(DELIVERY_TIMEOUT, consumer.join()).await.unwrap();
    assert!(
        matches!(result, Err(Error::InvalidMessage(_))),
        "{result:?}"
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_1_9_protobuf_replay_preserves_value_and_ids_on_a_new_topic() {
    assert!(runtime::ensure_runtime());
    let topic = harness::unique_topic("converted-protobuf");
    harness::ensure_topic(&topic).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = GrpcStreamConsumer::open(
        harness::grpc_channel().await,
        harness::grpc_consumer_options(),
        [eventmesh::Subscription::new(&topic)],
        move |message: Message| {
            tx.send(message).unwrap();
            async { Ok(()) }
        },
    )
    .await
    .unwrap();
    harness::let_stream_settle().await;

    // 从原始的 1.9 字符串出发构造数据，不要经过 2.x 的原生解码。
    let content = "A".repeat(128);
    let envelope = Any {
        type_url: String::new(),
        value: content.as_bytes().to_vec(),
    };
    let event = EventBuilderV10::new()
        .id("u1")
        .source("urn:orders:legacy")
        .ty("orders.created")
        .subject(&topic)
        .extension("uniqueid", "u1")
        .extension("seqnum", "s1")
        .data(
            "application/protobuf",
            Data::Binary(envelope.encode_to_vec()),
        )
        .build()
        .unwrap();
    harness::grpc_producer().await.publish(event).await.unwrap();
    let received = timeout(DELIVERY_TIMEOUT, rx.recv()).await.unwrap().unwrap();
    let Message::CloudEvent(event) = received else {
        panic!("expected a CloudEvent");
    };
    let Some(Data::Binary(bytes)) = event.data() else {
        panic!("expected a binary protobuf envelope");
    };
    let decoded = Any::decode(bytes.as_slice()).unwrap();
    assert_eq!(decoded.value, content.as_bytes());
    assert_eq!(event.extension("uniqueid").unwrap().to_string(), "u1");
    assert_eq!(event.extension("seqnum").unwrap().to_string(), "s1");
    consumer.unsubscribe_all().await.unwrap();
    consumer.join().await.unwrap();
}
