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

//! E2e: HTTP producer operations through the v2 facade.

use eventmesh::EventMeshMessage;

use crate::harness::{ensure_topic, http_producer, http_warm_topic, unique_topic};
use crate::require_runtime;
use std::time::Duration;

async fn receive(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<EventMeshMessage>,
) -> EventMeshMessage {
    tokio::time::timeout(Duration::from_secs(15), receiver.recv())
        .await
        .expect("timed out waiting for HTTP delivery")
        .expect("handler channel closed")
}

#[tokio::test(flavor = "multi_thread")]
async fn http_publish_single() {
    require_runtime!();
    let topic = unique_topic("http-pub-single");
    ensure_topic(&topic).await;
    let (handle, mut receiver) = http_warm_topic(&topic).await;

    http_producer()
        .publish(
            EventMeshMessage::new(&topic, "hello from rust http e2e")
                .unwrap()
                .with_ttl_millis(2_147_483_648)
                .with_data_content_type("text/plain")
                .with_biz_seq_no(" ")
                .with_unique_id("business-id")
                .with_property("tenant", "sales")
                .unwrap()
                .with_property("url", "/orders")
                .unwrap(),
        )
        .await
        .expect("HTTP publish");
    let delivery = receive(&mut receiver).await;
    assert_eq!(delivery.content(), "hello from rust http e2e");
    assert_eq!(delivery.ttl_millis(), Some(2_147_483_648));
    assert!(delivery
        .biz_seq_no()
        .is_some_and(|id| !id.trim().is_empty()));
    assert_eq!(delivery.unique_id(), Some("business-id"));
    assert_eq!(delivery.get_prop("tenant"), Some("sales"));
    assert_eq!(delivery.get_prop("url"), Some("/orders"));
    assert!(delivery.get_prop("uniq99key").is_some());
    // Runtime 1.12 forwards only extensions for native callbacks. A Runtime
    // that includes the standard media type must preserve its value.
    if let Some(media_type) = delivery.data_content_type() {
        assert_eq!(media_type, "text/plain");
    }
    handle.close().await.unwrap();
}
