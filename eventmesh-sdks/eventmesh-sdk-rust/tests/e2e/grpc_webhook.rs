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

//! 端到端测试：gRPC Webhook 注册与 HTTP 回调投递。

use std::time::{Duration, Instant};

use axum::{http::HeaderMap, routing::post, Json, Router};
use cloudevents::{EventBuilder, EventBuilderV10};
use eventmesh::{
    grpc::GrpcWebhookConsumer,
    http::codec::{parse_push_body, WebhookReply},
    subscription::Subscription,
    Error, EventMeshMessage,
};
use tokio::{net::TcpListener, sync::mpsc};

use crate::harness::{
    consumer_group, ensure_topic, grpc_channel, grpc_producer, let_stream_settle,
    start_webhook_server, unique_topic,
};
use crate::require_runtime;
use crate::runtime::webhook_host;

async fn register_webhook(topic: &str, url: &str) -> GrpcWebhookConsumer {
    let webhook = GrpcWebhookConsumer::new(grpc_channel().await, consumer_group())
        .expect("build gRPC webhook consumer");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match webhook.subscribe([Subscription::new(topic)], url).await {
            Ok(()) => break,
            Err(error @ Error::Server { code: 17, .. }) => {
                // 该用例独享消费组和 Topic。Runtime 可能在 Broker 重启失败前已经把
                // 订阅记录下来了，重试前先显式清理掉。
                webhook
                    .unsubscribe([Subscription::new(topic)], url)
                    .await
                    .expect("remove failed webhook registration before retry");
                assert!(Instant::now() < deadline, "register gRPC webhook: {error}");
                tracing::debug!(%error, "gRPC webhook registration is waiting for runtime routes");
            }
            Err(Error::Timeout(_)) if Instant::now() < deadline => {}
            Err(error) => panic!("register gRPC webhook: {error}"),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let_stream_settle().await;
    webhook
}

async fn unregister_webhook(webhook: GrpcWebhookConsumer, topic: &str, url: &str) {
    webhook
        .unsubscribe([Subscription::new(topic)], url)
        .await
        .expect("unregister gRPC webhook");
    webhook.shutdown();
    webhook.join().await.expect("join gRPC webhook consumer");
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_webhook_consumer_receives_delivery() {
    require_runtime!();
    let topic = unique_topic("grpc-webhook");
    ensure_topic(&topic).await;

    // 这里刻意不通过 HTTP 客户端注册回调，确保只有 gRPC 这一侧负责管理 Runtime 上的订阅。
    let (webhook_server, mut receiver) = start_webhook_server().await;
    let webhook = register_webhook(&topic, webhook_server.webhook_url()).await;

    grpc_producer()
        .await
        .publish(EventMeshMessage::new(&topic, "delivered-via-grpc-webhook").unwrap())
        .await
        .expect("publish to gRPC webhook");
    let delivered = tokio::time::timeout(Duration::from_secs(15), receiver.recv())
        .await
        .expect("timed out waiting for gRPC webhook callback")
        .expect("webhook handler channel closed");
    webhook.close().await.expect("close gRPC webhook consumer");
    assert_eq!(delivered.content(), "delivered-via-grpc-webhook");
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_webhook_rejects_data_only_cloud_event() {
    require_runtime!();
    let topic = unique_topic("grpc-webhook-ce");
    ensure_topic(&topic).await;

    // 在解码前先把真实收到的回调原样截获下来。不能把“没收到消息”或超时当成
    // SDK 拒绝了不完整事件的证据。
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://{}:{port}/eventmesh/callback", webhook_host());
    let (tx, mut rx) = mpsc::channel(1);
    let app = Router::new().route(
        "/eventmesh/callback",
        post(move |headers: HeaderMap, body: String| async move {
            let _ = tx.try_send((headers, body));
            Json(WebhookReply::ok())
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let webhook = register_webhook(&topic, &url).await;
    let data = serde_json::json!({"order": 1});
    let event = EventBuilderV10::new()
        .id("outer")
        .source("urn:orders")
        .ty("order.created")
        .subject(&topic)
        .data("application/json", data.clone())
        .build()
        .unwrap();
    grpc_producer().await.publish(event).await.unwrap();
    let (headers, body) = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("timed out waiting for gRPC CloudEvent webhook")
        .expect("webhook capture channel closed");
    unregister_webhook(webhook, &topic, &url).await;
    server.abort();

    let push = parse_push_body(&body).expect("decode webhook form");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&push.content).unwrap(),
        data
    );
    assert!(matches!(
        push.to_message(&headers),
        Err(Error::Unsupported(_))
    ));
}
