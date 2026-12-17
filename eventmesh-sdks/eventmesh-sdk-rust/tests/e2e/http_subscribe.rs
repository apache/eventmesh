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

//! End-to-end HTTP webhook registration, delivery and batch changes.

use std::time::Duration;

use eventmesh::{
    message::{EventMeshMessage, Message},
    subscription::Subscription,
    webhook::WebhookOptions,
    Error,
};

use crate::harness::{
    ensure_topic, free_port, http_client, http_producer, http_warm_topic, http_warm_topic_as,
    let_stream_settle, start_webhook_server, unique_topic, wait_for_client_group,
    CollectingListener,
};
use crate::require_runtime;
use crate::runtime::webhook_host;

async fn receive(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<EventMeshMessage>,
) -> EventMeshMessage {
    tokio::time::timeout(Duration::from_secs(15), receiver.recv())
        .await
        .expect("timed out waiting for webhook delivery")
        .expect("handler channel closed")
}

#[tokio::test(flavor = "multi_thread")]
async fn http_subscribe_and_receive() {
    require_runtime!();
    let topic = unique_topic("http-sub-recv");
    ensure_topic(&topic).await;
    let (consumer, mut receiver) = http_warm_topic(&topic).await;

    let producer = http_producer();
    producer
        .publish(Message::from(
            EventMeshMessage::new(&topic, "delivered-via-http").unwrap(),
        ))
        .await
        .expect("HTTP publish");
    let message = receive(&mut receiver).await;
    assert_eq!(message.content(), "delivered-via-http");
    let context = message.delivery_context().unwrap();
    for key in ["passwd", "token"] {
        assert_eq!(context.attribute(key), None);
        assert_eq!(message.get_prop(key), None);
    }
    for key in [
        "eventmeshcluster",
        "eventmeship",
        "eventmeshenv",
        "eventmeshidc",
    ] {
        assert!(
            context.attribute(key).is_some(),
            "missing Runtime header {key}"
        );
    }
    consumer
        .subscribe_all([Subscription::new(&topic)])
        .await
        .expect("identical registration is a local no-op");
    assert!(matches!(
        consumer
            .subscribe_all([Subscription::new(unique_topic("http-extra"))])
            .await,
        Err(Error::Unsupported(_))
    ));
    producer
        .publish(Message::from(
            EventMeshMessage::new(&topic, "after-registration-attempts").unwrap(),
        ))
        .await
        .expect("HTTP publish to original subscription");
    assert_eq!(
        receive(&mut receiver).await.content(),
        "after-registration-attempts"
    );
    consumer.close().await.expect("close HTTP consumer");
}

#[tokio::test(flavor = "multi_thread")]
async fn http_external_callbacks_have_independent_lifetimes() {
    require_runtime!();
    let topic = unique_topic("http-external");
    ensure_topic(&topic).await;
    let client = http_client();
    let (first_server, mut first_rx) = start_webhook_server().await;
    let (second_server, mut second_rx) = start_webhook_server().await;
    let first_group = unique_topic("http-first");
    let second_group = unique_topic("http-second");
    let first = client
        .webhook_registration(&first_group, first_server.webhook_url())
        .unwrap();
    let second = client
        .webhook_registration(&second_group, second_server.webhook_url())
        .unwrap();
    for handle in [&first, &second] {
        handle
            .subscribe_all([Subscription::new(&topic)])
            .await
            .unwrap();
    }
    let_stream_settle().await;
    let producer = http_producer();
    producer
        .publish(EventMeshMessage::new(&topic, "both").unwrap().into())
        .await
        .unwrap();
    assert_eq!(receive(&mut first_rx).await.content(), "both");
    assert_eq!(receive(&mut second_rx).await.content(), "both");

    first.close().await.unwrap();
    wait_for_client_group("http", &first_group, false).await;
    wait_for_client_group("http", &second_group, true).await;
    producer
        .publish(EventMeshMessage::new(&topic, "remaining").unwrap().into())
        .await
        .unwrap();
    assert_eq!(receive(&mut second_rx).await.content(), "remaining");
    second.close().await.unwrap();
    wait_for_client_group("http", &second_group, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn http_unsubscribe_stops_delivery() {
    require_runtime!();
    let topic = unique_topic("http-sub-unsub");
    let consumer_group = unique_topic("consumer-group");
    ensure_topic(&topic).await;
    let (consumer, mut receiver) = http_warm_topic_as(&topic, consumer_group.clone()).await;
    let producer = http_producer();
    wait_for_client_group("http", &consumer_group, true).await;

    producer
        .publish(Message::from(
            EventMeshMessage::new(&topic, "before-http-unsub").unwrap(),
        ))
        .await
        .expect("HTTP publish before unsubscribe");
    let _ = receive(&mut receiver).await;

    consumer.unsubscribe_all().await.expect("HTTP unsubscribe");
    wait_for_client_group("http", &consumer_group, false).await;

    producer
        .publish(Message::from(
            EventMeshMessage::new(&topic, "after-http-unsub").unwrap(),
        ))
        .await
        .expect("HTTP publish after unsubscribe");
    assert!(
        tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .is_err(),
        "unexpected delivery or stopped handler after unsubscribe"
    );
    consumer.close().await.expect("close HTTP consumer");
}

#[tokio::test(flavor = "multi_thread")]
async fn http_requires_a_complete_batch_and_unregisters_both_topics() {
    require_runtime!();
    let requested_topic = unique_topic("http-unsub-requested");
    let retained_topic = unique_topic("http-unsub-retained");
    let consumer_group = unique_topic("http-unsub-group");
    ensure_topic(&requested_topic).await;
    ensure_topic(&retained_topic).await;
    let (listener, mut receiver) = CollectingListener::new();
    let port = free_port();
    let consumer = http_client()
        .consumer(
            &consumer_group,
            WebhookOptions::new(format!("0.0.0.0:{port}").parse().unwrap()).with_advertise_url(
                format!("http://{}:{port}/eventmesh/callback", webhook_host()),
            ),
            [
                Subscription::new(&requested_topic),
                Subscription::new(&retained_topic),
            ],
            listener,
        )
        .await
        .expect("subscribe both topics together");
    let_stream_settle().await;
    let producer = http_producer();
    producer
        .publish(Message::from(
            EventMeshMessage::new(&retained_topic, "before-partial-registration").unwrap(),
        ))
        .await
        .expect("publish before partial registration");
    assert_eq!(
        receive(&mut receiver).await.content(),
        "before-partial-registration"
    );

    assert!(matches!(
        consumer
            .subscribe_all([Subscription::new(&requested_topic)])
            .await,
        Err(Error::Unsupported(_))
    ));
    wait_for_client_group("http", &consumer_group, true).await;
    for topic in [&requested_topic, &retained_topic] {
        producer
            .publish(Message::from(
                EventMeshMessage::new(topic, "after-rejected-registration").unwrap(),
            ))
            .await
            .expect("publish to each active subscription");
        let received = receive(&mut receiver).await;
        assert_eq!(received.topic(), topic);
        assert_eq!(received.content(), "after-rejected-registration");
    }
    consumer
        .unsubscribe_all()
        .await
        .expect("remove both topics");
    wait_for_client_group("http", &consumer_group, false).await;

    // Reuse the same callback and group after fully removing the original batch.
    let replacement = unique_topic("http-replacement");
    ensure_topic(&replacement).await;
    consumer
        .subscribe_all([Subscription::new(&replacement)])
        .await
        .expect("register a new batch on the running callback server");
    wait_for_client_group("http", &consumer_group, true).await;
    let_stream_settle().await;
    producer
        .publish(
            EventMeshMessage::new(&replacement, "after-replacement")
                .unwrap()
                .into(),
        )
        .await
        .expect("publish to replacement subscription");
    let received = receive(&mut receiver).await;
    assert_eq!(received.topic(), replacement);
    assert_eq!(received.content(), "after-replacement");
    consumer.close().await.expect("close HTTP consumer");
    wait_for_client_group("http", &consumer_group, false).await;
}
