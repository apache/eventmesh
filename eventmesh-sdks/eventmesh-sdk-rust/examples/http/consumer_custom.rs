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
    combine_cleanup_results,
    config::{Credentials, Endpoint, HttpConfig},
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

    let endpoint = Endpoint::new("127.0.0.1", 10_105)?;
    // Credentials for the bundled Docker Compose runtime. Replace for your deployment.
    let config = HttpConfig::new(endpoint)
        .with_credentials(Credentials::new().with_basic("eventmesh", "eventmesh"));
    let client = HttpClient::new(config)?;
    let registration = client.webhook_registration("rust-sdk-http-custom", webhook_url)?;
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut server = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .into_future();

    // Runtime can deliver a callback before the subscription RPC returns.
    let result = tokio::select! {
        result = &mut server => {
            return combine_cleanup_results(result.map_err(Error::from), registration.close().await);
        }
        signal = tokio::signal::ctrl_c() => signal.map_err(Error::from),
        result = async {
            registration
                .subscribe_all([Subscription::new("rust-sdk-http-events")])
                .await?;
            registration.join().await
        } => result,
    };

    // Keep serving during unregister, even after a failed or cancelled startup.
    let unregister = async {
        let cleanup = registration.close().await;
        let _ = stop.send(());
        combine_cleanup_results(result, cleanup)
    };
    let (operation, drained) = tokio::join!(unregister, server);
    combine_cleanup_results(operation, drained.map_err(Error::from))
}
