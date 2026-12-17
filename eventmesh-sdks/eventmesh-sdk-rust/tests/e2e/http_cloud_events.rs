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

//! E2e: HTTP CloudEvents publishing and delivery to the managed HTTP webhook.

use std::{net::SocketAddr, time::Duration};

use cloudevents::{AttributesReader, Data, Event, EventBuilder, EventBuilderV03, EventBuilderV10};
use eventmesh::{
    message::Message,
    subscription::Subscription,
    webhook::{NotificationHandler, WebhookOptions},
    Result,
};
use serde_json::json;
use tokio::sync::mpsc;

use crate::harness::{
    consumer_group, ensure_topic, free_port, http_client, http_producer, let_stream_settle,
    unique_topic,
};
use crate::require_runtime;
use crate::runtime::webhook_host;

struct CloudEventListener(mpsc::UnboundedSender<Event>);

impl NotificationHandler for CloudEventListener {
    async fn notify(&self, message: Message) -> Result<()> {
        let event = match message {
            Message::CloudEvent(event) => event,
            Message::EventMesh(message) => {
                panic!("expected HTTP CloudEvent to preserve its dialect, got {message:?}")
            }
            _ => panic!("expected HTTP CloudEvent"),
        };
        let _ = self.0.send(event);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn http_publish_cloud_event() {
    require_runtime!();
    let topic = unique_topic("http-ce-pub");
    ensure_topic(&topic).await;
    let (tx, mut receiver) = mpsc::unbounded_channel();
    let port = free_port();
    let bind_address: SocketAddr = format!("0.0.0.0:{port}").parse().expect("webhook address");
    let advertise_url = format!("http://{}:{port}/eventmesh/callback", webhook_host());
    let consumer = http_client()
        .consumer(
            consumer_group(),
            WebhookOptions::new(bind_address).with_advertise_url(advertise_url),
            [Subscription::new(&topic)],
            CloudEventListener(tx),
        )
        .await
        .expect("open HTTP CloudEvent consumer");
    let_stream_settle().await;

    let event = EventBuilderV10::new()
        .id("http-ce-e2e-1")
        .source("https://eventmesh.apache.org/rust-sdk")
        .ty("com.example.rust.http")
        .extension("clienttype", "mobile")
        .extension("consumergroup", "customers")
        .subject(&topic)
        .data(
            "application/json",
            r#"{"msg":"hello from HTTP CloudEvents"}"#,
        )
        .build()
        .expect("valid CloudEvent");
    let legacy = EventBuilderV03::from(event.clone())
        .id("http-ce-e2e-03")
        .build()
        .expect("valid CloudEvent 0.3");
    let problem = EventBuilderV10::from(event.clone())
        .id("http-ce-e2e-problem")
        .extension("bizseqno", "http-order-1")
        .extension("seqnum", " ")
        .data(
            "application/problem+json; charset=utf-8",
            json!({"msg": "hello from HTTP CloudEvents"}),
        )
        .build()
        .unwrap();
    let expected = Data::Json(json!({"msg": "hello from HTTP CloudEvents"}));
    let mut cases = vec![
        (event.clone(), expected.clone()),
        (legacy, expected.clone()),
        (problem, expected),
    ];
    for (media, value) in [
        ("application/merge-patch+json", Data::Json(json!("42"))),
        ("application/vnd.api+json", Data::Json(json!({"a": 1}))),
        ("Application/JSON", Data::Json(json!("true"))),
        ("application/json-seq", Data::Binary(b"\x1e1\n".to_vec())),
    ] {
        let current = EventBuilderV10::from(event.clone())
            .id(format!("http-ce-1-{media}"))
            .data(media, value.clone())
            .build()
            .unwrap();
        let legacy = EventBuilderV03::from(current.clone())
            .id(format!("http-ce-03-{media}"))
            .build()
            .unwrap();
        cases.push((current, value.clone()));
        cases.push((legacy, value));
    }
    let producer = http_producer();
    for (outbound, expected) in cases {
        let version = outbound.specversion();
        let content_type = outbound.datacontenttype().unwrap().to_owned();
        producer
            .publish(outbound)
            .await
            .expect("publish HTTP CloudEvent");

        let received = tokio::time::timeout(Duration::from_secs(20), receiver.recv())
            .await
            .expect("timed out waiting for HTTP CloudEvent delivery")
            .expect("CloudEvent handler channel closed");
        assert_eq!(received.subject(), Some(topic.as_str()));
        assert_eq!(received.specversion(), version);
        assert_eq!(received.datacontenttype(), Some(content_type.as_str()));
        assert_eq!(
            received.extension("clienttype").unwrap().to_string(),
            "mobile"
        );
        assert_eq!(
            received.extension("consumergroup").unwrap().to_string(),
            "customers"
        );
        assert_eq!(
            received.extension("protocolversion").unwrap().to_string(),
            version.as_str()
        );
        assert_eq!(received.data(), Some(&expected));
    }
    consumer.close().await.expect("close HTTP consumer");
}
