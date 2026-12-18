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

//! 端到端测试：通过 v2 外观接口验证 TCP 同步 Request/Reply。

use eventmesh::{
    message::EventMeshMessage,
    subscription::{DeliveryType, Subscription},
};

use crate::harness::{
    consumer_group, ensure_topic, let_tcp_subscription_settle, reply_to_ping, serialize_tcp_e2e,
    tcp_client, tcp_producer, unique_topic, wait_for_tcp_session_count, CollectingListener,
};
use crate::require_runtime;

#[tokio::test(flavor = "multi_thread")]
async fn tcp_request_reply_roundtrip() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("tcp-req-reply");
    ensure_topic(&topic).await;
    // 顺带验证消费组切换投递模式，避免额外再等一轮 Broker Rebalance。
    // 单个会话退订时，消费组原有的投递模式会一直保留，直到最后一个异步会话离开该 Topic。
    let group = consumer_group();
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
        .request_consumer(group, reply_to_ping)
        .await
        .expect("open TCP request/reply consumer");
    consumer
        .subscribe(Subscription::new(&topic).with_delivery_type(DeliveryType::Sync))
        .await
        .expect("subscribe TCP request/reply consumer");
    wait_for_tcp_session_count(&topic, 1).await;
    let_tcp_subscription_settle().await;

    let producer = tcp_producer().await;
    // 历史迁移过来的记录可能带着空白 ID。如果把它们当成用户属性原样发给 RocketMQ，
    // 请求还没到处理函数就会被直接拒掉。
    let request = EventMeshMessage::new(&topic, "ping")
        .unwrap()
        .with_biz_seq_no(" ")
        .with_unique_id("")
        .with_property("tenant", "alpha")
        .unwrap()
        .with_property("url", "/ping")
        .unwrap();
    let reply = producer
        .request_reply(request)
        .await
        .expect("TCP request/reply");
    producer.shutdown();
    producer.join().await.expect("join TCP producer");
    consumer.shutdown();
    consumer.join().await.expect("join TCP consumer");

    let reply = reply.into_event_mesh().unwrap();
    assert_eq!(reply.content(), "pong");
    assert_eq!(reply.get_prop("tenant"), None);
    assert_eq!(reply.get_prop("url"), Some("/pong"));
}
