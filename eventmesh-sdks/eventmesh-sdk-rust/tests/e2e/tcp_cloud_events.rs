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

//! 端到端测试：通过 v2 消息枚举验证 TCP CloudEvents 发布与 Request/Reply。

use std::time::Duration;

use cloudevents::{
    event::ExtensionValue, AttributesReader, Data, Event, EventBuilder, EventBuilderV10,
};
use eventmesh::{message::Message, DeliveryType, Error, NotificationHandler, Result, Subscription};
use tokio::sync::mpsc;

use crate::harness::{
    consumer_group, ensure_topic, let_tcp_subscription_settle, serialize_tcp_e2e, tcp_client,
    tcp_producer, unique_topic,
};
use crate::require_runtime;

struct CloudEventListener {
    tx: mpsc::UnboundedSender<Event>,
}

impl NotificationHandler for CloudEventListener {
    async fn notify(&self, message: Message) -> Result<()> {
        if let Message::CloudEvent(event) = message {
            let _ = self.tx.send(event);
        }
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_publish_cloud_event() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-ce-pub");
    ensure_topic(&topic).await;
    let (tx, mut receiver) = mpsc::unbounded_channel();
    let consumer = tcp_client()
        .consumer(consumer_group(), CloudEventListener { tx })
        .await
        .expect("open TCP CloudEvent consumer");
    consumer
        .subscribe(Subscription::new(&topic))
        .await
        .expect("subscribe TCP CloudEvent consumer");
    let_tcp_subscription_settle().await;
    let producer = tcp_producer().await;

    let event = EventBuilderV10::new()
        .id("tcp-ce-e2e-1")
        .source("https://eventmesh.apache.org/rust-sdk")
        .ty("com.example.someevent")
        .subject(&topic)
        .extension("msgtype", "persistent")
        .data(
            "application/cloudevents+json",
            r#"{"msg":"hello from rust tcp cloudevents e2e"}"#,
        )
        .build()
        .expect("valid CloudEvent");
    // 提前拦截那些发送时虽然能拿到 ACK、但会在 Java 侧下行转换阶段失败的数据。
    // 拦截报错后，同一条连接依然可以继续正常发布合法消息。
    let mut binary = event.clone();
    binary.set_data_unchecked(Data::Binary(vec![0, 255]));
    let mut wide = event.clone();
    wide.set_extension("businessid", 4_294_967_297_i64);
    for invalid in [binary, wide] {
        assert!(matches!(
            producer.publish(invalid).await,
            Err(Error::InvalidMessage(_))
        ));
    }
    producer.publish(event).await.expect("publish CloudEvent");

    let received = tokio::time::timeout(Duration::from_secs(35), receiver.recv())
        .await
        .expect("timed out waiting for CloudEvent delivery")
        .expect("handler channel closed");
    assert_eq!(received.subject(), Some(topic.as_str()));
    assert_eq!(
        received.extension("msgtype").unwrap().to_string(),
        "persistent"
    );
    assert_eq!(
        received.data(),
        Some(&Data::Json(
            serde_json::json!({"msg":"hello from rust tcp cloudevents e2e"})
        ))
    );

    producer.shutdown();
    producer.join().await.expect("join TCP producer");
    consumer.shutdown();
    consumer.join().await.expect("join TCP consumer");
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_cloud_event_numeric_ttl_and_reply_subject() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-ce-request-ttl");
    ensure_topic(&topic).await;
    let consumer = tcp_client()
        .request_consumer(consumer_group(), |message: Message| async move {
            if let Message::CloudEvent(event) = &message {
                assert_eq!(event.extension("clienttype").unwrap().to_string(), "mobile");
                if event.id() == "fresh-reply" {
                    // 新构造的回复没有填 subject，编码器必须自动从原请求里补齐，
                    // 否则 Runtime 不会接收这条回复。
                    let reply = EventBuilderV10::new()
                        .id(event.id())
                        .source("urn:tcp:reply")
                        .ty("order.accepted")
                        .extension("bizseqno", "reply-seq")
                        .data(
                            "application/cloudevents+json",
                            serde_json::json!({"ok":true}),
                        )
                        .build()
                        .unwrap();
                    return Ok(reply.into());
                }
            }
            Ok(message)
        })
        .await
        .expect("open TCP CloudEvent echo consumer");
    consumer
        .subscribe(Subscription::new(&topic).with_delivery_type(DeliveryType::Sync))
        .await
        .expect("subscribe TCP CloudEvent echo consumer");
    let_tcp_subscription_settle().await;
    let producer = tcp_producer().await;

    for (id, ttl) in [
        ("string-ttl", ExtensionValue::from("4000")),
        ("integer-ttl", ExtensionValue::Integer(4000)),
        ("fresh-reply", ExtensionValue::from("4000")),
    ] {
        let request = EventBuilderV10::new()
            .id(id)
            .source("urn:tcp:request")
            .ty("order")
            .subject(&topic)
            .data(
                "application/cloudevents+json",
                serde_json::json!({"order": 1}),
            )
            .extension("ttl", ttl)
            .extension("seqnum", "request-seq")
            .extension("clienttype", "mobile")
            .build()
            .expect("valid CloudEvent");
        let reply = producer
            .request_reply_with_timeout(request, Duration::from_secs(5))
            .await
            .unwrap_or_else(|error| panic!("TCP {id} request failed: {error}"));
        let Message::CloudEvent(reply) = reply else {
            panic!("expected CloudEvent echo for {id}");
        };
        assert_eq!(reply.id(), id);
        if id == "fresh-reply" {
            assert_eq!(reply.ty(), "order.accepted");
            assert_eq!(
                reply.extension("bizseqno").unwrap().to_string(),
                "reply-seq"
            );
            assert!(reply.extension("seqnum").is_none());
            assert!(reply.extension("clienttype").is_none());
        } else {
            assert_eq!(reply.extension("clienttype").unwrap().to_string(), "mobile");
            assert_eq!(
                reply.extension("seqnum").unwrap().to_string(),
                "request-seq"
            );
        }
    }

    producer.shutdown();
    producer.join().await.expect("join TCP producer");
    consumer.shutdown();
    consumer.join().await.expect("join TCP consumer");
}
