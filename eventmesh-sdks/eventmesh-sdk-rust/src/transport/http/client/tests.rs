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

use std::sync::Arc;
use std::time::Duration;

use axum::{extract::State, routing::post, Router};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::*;
use crate::config::{Endpoint, EndpointSet};

#[test]
fn http_rejects_ambiguous_numeric_hosts() {
    let config = |host: &str| HttpConfig::new(Endpoint::new(host, 10105).unwrap());
    for host in ["127.1", "0177.0.0.1", "0x7f000001"] {
        assert!(matches!(
            HttpClient::new(config(host)),
            Err(Error::Config(_))
        ));
    }
    for host in ["LOCALHOST", "127.0.0.1", "[::1]", "::1"] {
        assert!(HttpClient::new(config(host)).is_ok());
    }
}

async fn start_node(
    name: &'static str,
    hits: Arc<tokio::sync::Mutex<Vec<&'static str>>>,
) -> (u16, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let app = Router::new()
        .route(
            "/",
            post(
                move |State(hits): State<Arc<tokio::sync::Mutex<Vec<&'static str>>>>| async move {
                    hits.lock().await.push(name);
                    r#"{"retCode":0}"#
                },
            ),
        )
        .with_state(hits);
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });
    (port, shutdown_tx)
}

#[tokio::test]
async fn weighted_round_robin_sends_requests_to_each_http_node() {
    let hits = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let (first_port, first_shutdown) = start_node("first", Arc::clone(&hits)).await;
    let (second_port, second_shutdown) = start_node("second", Arc::clone(&hits)).await;
    let endpoints = EndpointSet::new([
        Endpoint::new("127.0.0.1", first_port)
            .unwrap()
            .with_weight(1)
            .unwrap(),
        Endpoint::new("127.0.0.1", second_port)
            .unwrap()
            .with_weight(1)
            .unwrap(),
    ])
    .unwrap();
    let config = HttpConfig::new(endpoints)
        .with_load_balance(crate::config::LoadBalance::WeightedRoundRobin);
    let client = HttpClient::new(config).unwrap();

    for _ in 0..4 {
        assert_eq!(
            client.post_publish(&[], &[]).await.unwrap(),
            r#"{"retCode":0}"#
        );
    }
    assert_eq!(*hits.lock().await, ["first", "second", "first", "second"]);
    let _ = first_shutdown.send(());
    let _ = second_shutdown.send(());
}

#[tokio::test]
async fn service_unavailable_keeps_status_even_when_the_body_is_truncated() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    for body in ["busy", "bu"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
            }
            let response =
                format!("HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\n{body}");
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        });
        let endpoint = Endpoint::new("127.0.0.1", port).unwrap();
        let client = HttpClient::new(HttpConfig::new(endpoint)).unwrap();
        let error = client.post_publish(&[], &[]).await.unwrap_err();
        server.await.unwrap();

        let Error::Http {
            status: 503,
            message,
            ..
        } = &error
        else {
            panic!("expected HTTP 503, got {error:?}");
        };
        let source = std::error::Error::source(&error);
        if body == "busy" {
            assert_eq!(message, "busy");
            assert!(source.is_none());
        } else {
            assert!(source.unwrap().is::<reqwest::Error>());
        }
    }
}

#[tokio::test]
async fn request_timeout_uses_the_transport_independent_error_variant() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let _connection = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let endpoint = Endpoint::new("127.0.0.1", port).unwrap();
    let timeout = Duration::from_millis(25);
    let client = HttpClient::new(HttpConfig::new(endpoint).with_request_timeout(timeout)).unwrap();

    let error = client.post_publish(&[], &[]).await.unwrap_err();

    assert!(matches!(error, Error::Timeout(value) if value == timeout));
    server.abort();
}
