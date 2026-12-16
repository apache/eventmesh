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

//! E2e: TCP synchronous request/reply through the v2 facade.

use eventmesh::{
    message::{EventMeshMessage, Message},
    subscription::{DeliveryType, Subscription},
};

use crate::harness::{
    consumer_options, ensure_topic, let_tcp_subscription_settle, serialize_tcp_e2e, tcp_client,
    tcp_producer, unique_topic, wait_for_tcp_session_count, CollectingListener, ReplyingListener,
};
use crate::require_runtime;

#[tokio::test(flavor = "multi_thread")]
async fn tcp_request_reply_roundtrip() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-req-reply");
    ensure_topic(&topic).await;
    // Exercise a group migration without another broker rebalance wait.
    // An individual unsubscribe leaves the group's original delivery type
    // in effect until the last async session leaves the topic.
    let group = consumer_options();
    let mut old_sessions = Vec::new();
    for count in 1..=2 {
        let (listener, _receiver) = CollectingListener::new();
        let session = tcp_client()
            .consumer(group.clone(), listener)
            .await
            .expect("open async TCP session");
        session
            .subscribe(Subscription::new(&topic))
            .await
            .expect("subscribe with async delivery");
        wait_for_tcp_session_count(&topic, count).await;
        old_sessions.push(session);
    }
    while let Some(session) = old_sessions.pop() {
        session
            .unsubscribe_all()
            .await
            .expect("retire async subscriptions");
        wait_for_tcp_session_count(&topic, old_sessions.len()).await;
        session.shutdown();
        session.join().await.expect("join async TCP session");
    }

    let consumer = tcp_client()
        .request_consumer(
            group,
            ReplyingListener {
                reply_content: "pong".into(),
            },
        )
        .await
        .expect("open TCP request/reply consumer");
    consumer
        .subscribe(Subscription::new(&topic).with_delivery_type(DeliveryType::Sync))
        .await
        .expect("subscribe TCP request/reply consumer");
    wait_for_tcp_session_count(&topic, 1).await;
    let_tcp_subscription_settle().await;

    let producer = tcp_producer().await;
    // A migrated record can carry blank IDs. Sending them to RocketMQ as
    // user properties would reject this request before it reaches the handler.
    let request = EventMeshMessage::builder()
        .topic(&topic)
        .content("ping")
        .biz_seq_no(" ")
        .unique_id("")
        .build()
        .unwrap();
    let reply = producer
        .request_reply(request.into())
        .await
        .expect("TCP request/reply");
    producer.shutdown().await;
    producer.join().await.expect("join TCP producer");
    consumer.shutdown();
    consumer.join().await.expect("join TCP consumer");

    match reply {
        Message::EventMesh(message) => assert_eq!(message.content(), "pong"),
        #[cfg(feature = "cloud_events")]
        other => panic!("expected native reply, got {other:?}"),
    }
}
