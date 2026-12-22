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

use super::*;
use crate::subscription::DeliveryType;
use std::time::Duration;

#[cfg(feature = "http-server")]
fn broadcast(topic: &str) -> Subscription {
    Subscription::new(topic).with_delivery_mode(DeliveryMode::Broadcast)
}

#[cfg(feature = "http-server")]
mod outcomes;

fn make_registration() -> WebhookRegistration {
    let endpoint = crate::config::Endpoint::new("127.0.0.1", 10_105).unwrap();
    HttpClient::new(crate::config::HttpConfig::new(endpoint))
        .unwrap()
        .webhook_registration("test-group", "http://localhost:9999/cb")
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn cancelled_join_preserves_http_heartbeat_panic() {
    let consumer = make_registration();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    *consumer.heartbeat_handle.lock().await = BackgroundTask::new(tokio::spawn(async move {
        released.await.unwrap();
        panic!("heartbeat regression");
    }));
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_secs(1), consumer.join())
                .await
                .is_err()
        );
        consumer.shutdown();
    }
    release.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), consumer.join())
        .await
        .unwrap();
    assert!(matches!(result, Err(Error::ChannelClosed(message))
        if message.contains("heartbeat regression")));
}

#[tokio::test]
async fn registration_rejects_sync_subscription() {
    let consumer = make_registration();
    let item = Subscription::new("sync-topic").with_delivery_type(DeliveryType::Sync);
    let result = consumer.subscribe_all([item]).await;
    assert!(result.is_err());
    match result.unwrap_err() {
        Error::Unsupported(msg) => {
            assert!(msg.contains("request/reply"));
        }
        other => panic!("expected Unsupported, got {other:?}"),
    }
}

#[tokio::test]
async fn registration_rejects_mixed_sync_and_async() {
    let consumer = make_registration();
    let items = vec![
        Subscription::new("async-topic"),
        Subscription::new("sync-topic").with_delivery_type(DeliveryType::Sync),
    ];
    let result = consumer.subscribe_all(items).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), Error::Unsupported(_)));
}

#[tokio::test]
async fn registration_rejects_empty_items() {
    let consumer = make_registration();
    let result = consumer.subscribe_all([]).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), Error::InvalidArgument(_)));
}

#[tokio::test]
async fn registration_rejects_duplicate_topics_within_one_batch() {
    let registration = make_registration();
    let result = registration
        .subscribe_all([Subscription::new("orders"), Subscription::new("orders")])
        .await;
    assert!(matches!(result, Err(Error::InvalidArgument(_))));
}

#[tokio::test]
async fn registration_validates_topics_and_callback_urls() {
    let registration = make_registration();
    assert!(matches!(
        registration.subscribe_all([Subscription::new("")]).await,
        Err(Error::InvalidArgument(_))
    ));
    let endpoint = crate::config::Endpoint::new("127.0.0.1", 10_105).unwrap();
    let client = HttpClient::new(crate::config::HttpConfig::new(endpoint)).unwrap();
    assert!(matches!(
        client.webhook_registration("test-group", "/callback"),
        Err(Error::InvalidArgument(_))
    ));
}
