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

//! Host an EventMesh webhook in an application-owned axum router.

use std::future::IntoFuture;

use axum::{body::Bytes, http::HeaderMap, response::IntoResponse, routing::post, Json, Router};
use eventmesh::{
    config::{ConsumerOptions, Credentials, Endpoint, EndpointSet, HttpConfig},
    http::codec::{parse_push_body, WebhookReply},
    subscription::Subscription,
    Error, HttpClient,
};

async fn webhook(headers: HeaderMap, body: Bytes) -> impl IntoResponse {
    let body = match std::str::from_utf8(&body) {
        Ok(body) => body,
        Err(_) => return Json(WebhookReply::retry("invalid UTF-8")),
    };
    match parse_push_body(body).and_then(|push| push.to_message(&headers)) {
        Ok(message) => {
            println!("received {:?}", message.kind());
            Json(WebhookReply::ok())
        }
        Err(error) => {
            eprintln!("invalid webhook delivery: {error}");
            Json(WebhookReply::retry("invalid delivery"))
        }
    }
}

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    // Docker resolves this callback through host.docker.internal; use a reachable host
    // address when running EventMesh elsewhere.
    let address: std::net::SocketAddr = "0.0.0.0:8081".parse().expect("valid bind address");
    let webhook_url = "http://host.docker.internal:8081/eventmesh/callback";
    let listener = tokio::net::TcpListener::bind(address).await?;
    let app = Router::new().route("/eventmesh/callback", post(webhook));

    let endpoints = EndpointSet::new([Endpoint::new("127.0.0.1", 10_105)?])?;
    // Credentials for the bundled Docker Compose runtime. Replace for your deployment.
    let config = HttpConfig::new(endpoints)
        .with_credentials(Credentials::new().with_basic("eventmesh", "eventmesh"));
    let client = HttpClient::new(config)?;
    let consumer = client.webhook_registration(ConsumerOptions::new("test-consumerGroup"))?;
    let operation: eventmesh::Result<()> = async {
        consumer
            .subscribe(Subscription::new("test-topic-rust-sdk"), webhook_url)
            .await?;
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let mut server = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .into_future();
        let result = tokio::select! {
            result = &mut server => return result.map_err(Error::from),
            result = consumer.join() => result,
            signal = tokio::signal::ctrl_c() => signal.map_err(Error::from),
        };
        // Drain in-flight callbacks on either Ctrl-C or heartbeat failure.
        let _ = stop.send(());
        server.await?;
        result
    }
    .await;

    // Runtime may have registered the callback even if subscribe returned an error.
    match (operation, consumer.close().await) {
        (Err(operation), Err(shutdown)) => Err(Error::Cleanup {
            operation: Box::new(operation),
            shutdown: Box::new(shutdown),
        }),
        (operation, shutdown) => operation.and(shutdown),
    }
}
