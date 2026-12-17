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

use std::future::pending;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::*;

const LIMIT: Duration = Duration::from_secs(3);

#[tokio::test]
async fn aborting_standalone_server_stops_keep_alive_and_releases_shutdown_signal() {
    let calls = Arc::new(AtomicUsize::new(0));
    let invoked = calls.clone();
    let (signal, dropped) = oneshot::channel::<()>();
    let server = WebhookServer::bind("127.0.0.1:0".parse().unwrap(), move |_| {
        invoked.fetch_add(1, Ordering::SeqCst);
        async { Ok(()) }
    })
    .await
    .unwrap()
    .with_graceful_shutdown(async move {
        let _alive = signal;
        pending().await
    });
    let url = server.url();
    let task = tokio::spawn(server.into_future());
    let http = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .timeout(LIMIT)
        .build()
        .unwrap();
    let push = || http.post(&url).body("topic=orders&content=x").send();
    let reply: serde_json::Value = push().await.unwrap().json().await.unwrap();
    assert_eq!(reply["retCode"], 1);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    // An existing connection can race graceful shutdown. It may return
    // RETRY or close, but it must never dispatch another callback.
    if let Ok(response) = push().await {
        let reply: serde_json::Value = response.json().await.unwrap();
        assert_eq!(reply["retCode"], 2);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    timeout(LIMIT, dropped)
        .await
        .expect("shutdown signal remained alive after cancellation")
        .unwrap_err();
}

#[tokio::test]
async fn aborting_standalone_server_cancels_inflight_handler_without_shutdown_signal() {
    let (entered, mut running) = mpsc::unbounded_channel();
    let server = WebhookServer::bind("127.0.0.1:0".parse().unwrap(), move |_| {
        let entered = entered.clone();
        async move {
            let (_alive, dropped) = oneshot::channel::<()>();
            entered.send(dropped).unwrap();
            pending().await
        }
    })
    .await
    .unwrap();
    let url = server.url();
    let task = tokio::spawn(server.into_future());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let push = tokio::spawn(http.post(url).body("topic=orders&content=x").send());
    let dropped = timeout(LIMIT, running.recv()).await.unwrap().unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    timeout(LIMIT, dropped)
        .await
        .expect("in-flight handler remained alive after cancellation")
        .unwrap_err();
    let response = timeout(LIMIT, push).await.unwrap().unwrap().unwrap();
    let reply: serde_json::Value = response.json().await.unwrap();
    assert_eq!(reply["retCode"], 2);
}
