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

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::{extract::State, http::HeaderMap, routing::post, Form, Json, Router};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

use super::HttpClient;
use crate::config::HttpConfig;
use crate::error::Error;
use crate::subscription::Subscription;
use crate::transport::http::WebhookServer;
use crate::webhook::WebhookOptions;
use crate::Message;

#[derive(Clone)]
struct RuntimeState {
    codes: Arc<Mutex<Vec<i32>>>,
    subscribe_code: i32,
    rejected_unsubscribes_remaining: Arc<AtomicUsize>,
}

async fn runtime_reply(
    State(state): State<RuntimeState>,
    headers: HeaderMap,
    Form(body): Form<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let code = headers
        .get("code")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .unwrap_or_default();
    state.codes.lock().await.push(code);
    if code == crate::common::status_code::RequestCode::MSG_SEND_ASYNC
        && body.get("content").is_some_and(String::is_empty)
    {
        return Json(serde_json::json!({"retCode": 15, "retMsg": "empty message body"}));
    }
    let reject_unsubscribe = if code == crate::common::status_code::RequestCode::UNSUBSCRIBE {
        let counter = &state.rejected_unsubscribes_remaining;
        let mut remaining = counter.load(Ordering::Relaxed);
        loop {
            if remaining == 0 {
                break false;
            }
            match counter.compare_exchange_weak(
                remaining,
                remaining - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break true,
                Err(actual) => remaining = actual,
            }
        }
    } else {
        false
    };
    let ret_code = if code == crate::common::status_code::RequestCode::SUBSCRIBE {
        state.subscribe_code
    } else if reject_unsubscribe {
        17
    } else {
        0
    };
    Json(serde_json::json!({"retCode": ret_code, "retMsg": "test"}))
}

async fn mock_runtime(
    subscribe_code: i32,
    rejected_unsubscribes: usize,
) -> (HttpClient, Arc<Mutex<Vec<i32>>>, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let codes = Arc::new(Mutex::new(Vec::new()));
    let state = RuntimeState {
        codes: Arc::clone(&codes),
        subscribe_code,
        rejected_unsubscribes_remaining: Arc::new(AtomicUsize::new(rejected_unsubscribes)),
    };
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/", post(runtime_reply))
                .with_state(state),
        )
        .await
        .unwrap();
    });
    let endpoint = crate::config::Endpoint::new("127.0.0.1", address.port()).unwrap();
    let client = HttpClient::new(HttpConfig::new(endpoint)).unwrap();
    (client, codes, task)
}

fn available_address() -> std::net::SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    address
}

#[test]
fn webhook_registration_returns_error_without_a_tokio_runtime() {
    let endpoint = crate::config::Endpoint::new("127.0.0.1", 10_104).unwrap();
    let client = HttpClient::new(HttpConfig::new(endpoint)).unwrap();

    let result = client.webhook_registration("consumer-group", "http://127.0.0.1:8080/callback");

    assert!(matches!(
        result,
        Err(Error::Config(message)) if message.contains("active Tokio runtime")
    ));
}

#[test]
fn managed_consumer_checks_for_tokio_before_binding() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let endpoint = crate::config::Endpoint::new("127.0.0.1", 10_104).unwrap();
    let client = HttpClient::new(HttpConfig::new(endpoint)).unwrap();
    let consumer = std::pin::pin!(client.consumer(
        "consumer-group",
        WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
        [Subscription::new("orders")],
        |_| async { Ok(()) },
    ));
    assert!(matches!(
        consumer.poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Err(Error::Config(message))) if message.contains("active Tokio runtime")
    ));
}

#[tokio::test]
#[cfg(feature = "cloud_events")]
async fn publish_keeps_http_version_independent_of_cloud_event_version() {
    use crate::config::Endpoint;
    use cloudevents::{EventBuilder, EventBuilderV03, EventBuilderV10};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let (tx, mut requests) = mpsc::unbounded_channel();
    let handler = move |headers: HeaderMap, Form(body): Form<HashMap<String, String>>| async move {
        tx.send((headers, body)).unwrap();
        Json(serde_json::json!({"retCode": 0}))
    };
    let runtime = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/", post(handler)))
            .await
            .unwrap();
    });
    let client = HttpClient::new(HttpConfig::new(endpoint)).unwrap();
    let producer = client.producer("group").unwrap();
    let event = EventBuilderV10::new()
        .id("event-id")
        .source("urn:test")
        .ty("test")
        .subject("orders")
        .data("text/plain", "created")
        .build()
        .unwrap();
    let legacy = EventBuilderV03::from(event.clone()).build().unwrap();
    for (event, version) in [(legacy, "0.3"), (event, "1.0")] {
        producer.publish(event).await.unwrap();
        let (headers, form) = requests.try_recv().unwrap();
        assert_eq!(headers["version"], "1.0");
        assert_eq!(headers["protocolversion"], version);
        let body: serde_json::Value = serde_json::from_str(&form["content"]).unwrap();
        assert_eq!(body["specversion"], version);
    }
    runtime.abort();
}

#[tokio::test]
async fn empty_native_payload_reaches_runtime_and_preserves_storage_rejection() {
    let (client, _, runtime) = mock_runtime(0, 0).await;
    let producer = client.producer("group").unwrap();
    let message = crate::EventMeshMessage::new("orders", "").unwrap();
    assert!(matches!(
        producer.publish(message).await,
        Err(Error::Server { code: 15, message }) if message == "empty message body"
    ));
    runtime.abort();
}

#[tokio::test]
async fn invalid_native_property_names_never_reach_runtime() {
    let (client, codes, runtime) = mock_runtime(0, 0).await;
    let producer = client.producer("group").unwrap();
    let message = crate::EventMeshMessage::new("orders", "created")
        .unwrap()
        .with_property("order_id", "42")
        .unwrap();
    assert!(matches!(
        producer.publish(message).await,
        Err(Error::InvalidMessage(message)) if message.contains("order_id")
    ));
    assert!(codes.lock().await.is_empty());
    runtime.abort();
}

#[tokio::test]
async fn invalid_managed_routes_and_urls_never_reach_runtime() {
    let (client, codes, runtime) = mock_runtime(0, 0).await;
    let address = "127.0.0.1:0".parse().unwrap();
    for options in [
        WebhookOptions::new(address).with_local_path("/{topic}"),
        WebhookOptions::new(address).with_advertise_url("https://example.org/:topic"),
        WebhookOptions::new(address).with_advertise_url("http://example.org:65536/orders"),
        WebhookOptions::new(address)
            .with_local_path("/internal")
            .with_advertise_url("ftp://example.org/orders"),
        WebhookOptions::new("0.0.0.0:0".parse().unwrap()),
    ] {
        let result = client
            .consumer("group", options, [Subscription::new("orders")], |_| async {
                Ok(())
            })
            .await;
        assert!(matches!(
            result,
            Err(Error::Config(_) | Error::InvalidArgument(_))
        ));
    }
    assert!(codes.lock().await.is_empty());
    runtime.abort();
}

#[tokio::test]
async fn standalone_wildcard_bind_checks_only_the_final_local_route() {
    let address = "0.0.0.0:0".parse().unwrap();
    let server = WebhookServer::bind(address, |_| async { Ok(()) })
        .await
        .unwrap();
    server
        .with_graceful_shutdown(std::future::ready(()))
        .await
        .unwrap();

    let server = WebhookServer::bind(address, |_| async { Ok(()) })
        .await
        .unwrap();
    assert!(matches!(
        server.with_local_path("/orders/*tail").await,
        Err(Error::Config(_))
    ));
}

#[tokio::test]
async fn webhook_serves_advertised_path_or_explicit_proxy_target() {
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let address = "127.0.0.1:0".parse().unwrap();
    let server = WebhookServer::bind(address, |_| async { Ok(()) })
        .await
        .unwrap();
    let public = server
        .url()
        .replace("/eventmesh/callback", "/orders?source=mesh");
    let server = server.with_advertise_url(&public);
    let task = tokio::spawn(async move { server.await });
    // Standalone servers accept notifications without any registration.
    assert_eq!(push_ack(&public, "t").await, 1);
    let form = [
        ("topic", "t"),
        ("content", "created"),
        ("extFields", r#"{"rsp0group":"any-group"}"#),
    ];
    assert_eq!(push_form(&public, &form).await, 1);
    task.abort();

    let server = WebhookServer::bind(address, |_| async { Ok(()) })
        .await
        .unwrap();
    let bound = reqwest::Url::parse(&server.url()).unwrap();
    let server = server
        .with_local_path("/internal")
        .with_advertise_url("https://proxy.example/orders");
    assert_eq!(server.url(), "https://proxy.example/orders");
    let task = tokio::spawn(async move { server.await });
    for (path, status) in [("/internal", 200), ("/orders", 404)] {
        assert_eq!(
            http.post(bound.join(path).unwrap())
                .body("topic=t&content=x")
                .send()
                .await
                .unwrap()
                .status(),
            status
        );
    }
    task.abort();
}

#[tokio::test]
async fn webhook_limit_counts_encoded_bytes_before_dispatch() {
    let (client, _, runtime) = mock_runtime(0, 0).await;
    let address = "127.0.0.1:0".parse().unwrap();
    let content = "中".repeat(240_000);
    let form = serde_urlencoded::to_string([("topic", "orders"), ("content", &content)]).unwrap();
    assert!(content.len() < 2 * 1024 * 1024 && form.len() > 2 * 1024 * 1024);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let post = |url: &str| http.post(url).body(form.clone()).send();

    let server = WebhookServer::bind(address, |_| async { Ok(()) })
        .await
        .unwrap();
    let url = server.url();
    let task = tokio::spawn(async move { server.await });
    assert_eq!(post(&url).await.unwrap().status(), 413);
    task.abort();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = client
        .consumer(
            "group",
            WebhookOptions::new(address)
                .with_local_path("/orders")
                .with_max_body_bytes(form.len()),
            [Subscription::new("orders")],
            move |msg: Message| {
                let tx = tx.clone();
                async move {
                    tx.send(msg).unwrap();
                    Ok(())
                }
            },
        )
        .await
        .unwrap();
    let url = consumer.webhook_url();
    assert!(url.ends_with("/orders"));
    assert_eq!(post(url).await.unwrap().status(), 200);
    let message = rx.try_recv().unwrap();
    assert_eq!(message.as_event_mesh().unwrap().content(), content);
    let over = http
        .post(url)
        .body(format!("{form}x"))
        .send()
        .await
        .unwrap();
    assert_eq!(over.status(), 413);
    assert!(rx.try_recv().is_err());
    consumer.close().await.unwrap();
    runtime.abort();
}

#[tokio::test]
async fn managed_consumer_binds_before_registering() {
    let (client, codes, runtime) = mock_runtime(0, 0).await;
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = occupied.local_addr().unwrap();

    let result = client
        .consumer(
            "group",
            WebhookOptions::new(address),
            [Subscription::new("orders")],
            |_message| async { Ok(()) },
        )
        .await;

    assert!(matches!(result, Err(Error::Io(_))));
    assert!(
        codes.lock().await.is_empty(),
        "registration must not start before bind"
    );
    runtime.abort();
}

#[tokio::test]
async fn managed_resubscribe_keeps_the_bound_callback() {
    use crate::common::status_code::RequestCode;

    let (client, codes, runtime) = mock_runtime(0, 0).await;
    let consumer = client
        .consumer(
            "group",
            WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
            [Subscription::new("orders"), Subscription::new("payments")],
            |_message| async { Ok(()) },
        )
        .await
        .unwrap();
    let url = consumer.webhook_url().to_owned();
    consumer.resubscribe().await.unwrap();
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(url)
        .form(&[("content", "created"), ("topic", "orders")])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    consumer.close().await.unwrap();
    assert_eq!(
        *codes.lock().await,
        [
            RequestCode::SUBSCRIBE,
            RequestCode::SUBSCRIBE,
            RequestCode::UNSUBSCRIBE,
        ]
    );
    runtime.abort();
}

#[tokio::test]
async fn managed_consumer_keeps_serving_after_rejecting_incremental_registration() {
    use crate::config::{EndpointSet, LoadBalance};
    let (first, codes, runtime) = mock_runtime(0, 0).await;
    let (second, other_codes, other_runtime) = mock_runtime(0, 0).await;
    let endpoints = EndpointSet::new(
        [first, second].map(|client| client.config().endpoints().endpoints()[0].clone()),
    )
    .unwrap();
    let client = HttpClient::new(
        HttpConfig::new(endpoints).with_load_balance(LoadBalance::WeightedRoundRobin),
    )
    .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = client
        .consumer(
            "group",
            WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
            [Subscription::new("orders")],
            move |message: Message| {
                let tx = tx.clone();
                async move {
                    if message.as_event_mesh().unwrap().content() == "retry" {
                        return Err(Error::InvalidMessage("retry later".into()));
                    }
                    tx.send(message).unwrap();
                    Ok(())
                }
            },
        )
        .await
        .unwrap();

    assert!(matches!(
        consumer
            .subscribe_all([Subscription::new("payments")])
            .await,
        Err(Error::Unsupported(_))
    ));
    consumer
        .subscribe_all([Subscription::new("orders")])
        .await
        .unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    for (encoded_content, ack) in [("invalid%FF", 2), ("retry", 2), ("created", 1)] {
        let receipt: serde_json::Value = http
            .post(consumer.webhook_url())
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("topic=orders&content={encoded_content}"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(receipt["retCode"], ack);
    }
    let received = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received.as_event_mesh().unwrap().content(), "created");

    consumer.close().await.unwrap();
    let codes = codes.lock().await.clone();
    assert_eq!(
        codes,
        [
            crate::common::status_code::RequestCode::SUBSCRIBE,
            crate::common::status_code::RequestCode::UNSUBSCRIBE,
        ]
    );
    assert!(other_codes.lock().await.is_empty());
    runtime.abort();
    other_runtime.abort();
}

#[tokio::test]
async fn managed_callback_checks_the_form_group_before_dispatch() {
    let (client, _, runtime) = mock_runtime(0, 0).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = client
        .consumer(
            "current",
            WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
            [Subscription::new("orders")],
            move |msg: Message| {
                tx.send(msg).unwrap();
                std::future::ready(Ok(()))
            },
        )
        .await
        .unwrap();
    let url = consumer.webhook_url();
    for (extensions, expected) in [
        (r#"{"rsp0group":"old"}"#, 2),
        (r#"{"rsp0group":"current"}"#, 1),
        ("{}", 1),
    ] {
        let form = [
            ("topic", "orders"),
            ("content", "created"),
            ("extFields", extensions),
        ];
        assert_eq!(push_form(url, &form).await, expected);
        assert_eq!(rx.try_recv().is_ok(), expected == 1);
    }
    #[cfg(feature = "cloud_events")]
    {
        // The Runtime routes the outer form. A forwarded event can still
        // carry a different group from its original delivery.
        let event = r#"{"specversion":"1.0","id":"1","type":"created","source":"urn:test","subject":"orders","rsp0group":"old"}"#;
        for (extensions, expected) in [
            (r#"{"protocoltype":"cloudevents","rsp0group":"old"}"#, 2),
            (r#"{"protocoltype":"cloudevents","rsp0group":"current"}"#, 1),
            (r#"{"protocoltype":"cloudevents"}"#, 1),
        ] {
            let form = [
                ("topic", "orders"),
                ("content", event),
                ("extFields", extensions),
            ];
            assert_eq!(push_form(url, &form).await, expected);
            assert_eq!(rx.try_recv().is_ok(), expected == 1);
        }
    }
    consumer.close().await.unwrap();
    runtime.abort();
}

#[tokio::test]
async fn managed_callback_refuses_late_retries_after_unsubscribe_and_topic_change() {
    let (client, _, runtime) = mock_runtime(0, 0).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let consumer = client
        .consumer(
            "group",
            WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
            [Subscription::new("orders"), Subscription::new("returns")],
            move |msg: Message| {
                tx.send(msg).unwrap();
                std::future::ready(Ok(()))
            },
        )
        .await
        .unwrap();
    let url = consumer.webhook_url();
    for topic in ["orders", "returns"] {
        assert_eq!(push_ack(url, topic).await, 1);
        assert_eq!(
            rx.try_recv().unwrap().as_event_mesh().unwrap().topic(),
            topic
        );
    }
    consumer.unsubscribe_all().await.unwrap();
    for topic in ["orders", "returns"] {
        assert_eq!(push_ack(url, topic).await, 2);
    }
    consumer
        .subscribe_all([Subscription::new("payments"), Subscription::new("refunds")])
        .await
        .unwrap();
    for topic in ["orders", "returns"] {
        assert_eq!(push_ack(url, topic).await, 2);
    }
    assert!(rx.try_recv().is_err());
    for topic in ["payments", "refunds"] {
        assert_eq!(push_ack(url, topic).await, 1);
        assert_eq!(
            rx.try_recv().unwrap().as_event_mesh().unwrap().topic(),
            topic
        );
    }
    #[cfg(feature = "cloud_events")]
    {
        let event = r#"{"specversion":"1.0","id":"1","type":"created","source":"urn:test","subject":"payments"}"#;
        for (topic, expected) in [("orders", 2), ("refunds", 2), ("payments", 1)] {
            let form = [
                ("content", event),
                ("topic", topic),
                ("extFields", r#"{"protocoltype":"cloudevents"}"#),
            ];
            assert_eq!(push_form(url, &form).await, expected);
        }
        assert!(matches!(rx.try_recv(), Ok(Message::CloudEvent(_))));
        assert!(rx.try_recv().is_err());
    }
    consumer.close().await.unwrap();
    runtime.abort();
}

async fn push_ack(url: &str, topic: &str) -> i64 {
    push_form(url, &[("content", "created"), ("topic", topic)]).await
}

async fn push_form(url: &str, fields: &[(&str, &str)]) -> i64 {
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .post(url)
        .form(fields)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    response["retCode"].as_i64().unwrap()
}

#[tokio::test]
async fn managed_close_keeps_callback_running_until_unregister_finishes() {
    let unregister_entered = Arc::new(tokio::sync::Notify::new());
    let unregister_release = Arc::new(tokio::sync::Notify::new());
    let entered = unregister_entered.clone();
    let release = unregister_release.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/",
        post(move |headers: HeaderMap| {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                if headers["code"]
                    == crate::common::status_code::RequestCode::UNSUBSCRIBE.to_string()
                {
                    entered.notify_one();
                    release.notified().await;
                }
                Json(serde_json::json!({"retCode": 0}))
            }
        }),
    );
    let runtime = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let endpoint = crate::config::Endpoint::new("127.0.0.1", address.port()).unwrap();
    let client = HttpClient::new(HttpConfig::new(endpoint)).unwrap();
    let consumer = Arc::new(
        client
            .consumer(
                "group",
                WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                [Subscription::new("orders")],
                |_| async { Ok(()) },
            )
            .await
            .unwrap(),
    );
    let closing = consumer.clone();
    let close = tokio::spawn(async move { closing.close().await });
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        unregister_entered.notified(),
    )
    .await
    .unwrap();

    assert_eq!(push_ack(consumer.webhook_url(), "orders").await, 1);
    assert!(!close.is_finished());

    unregister_release.notify_one();
    close.await.unwrap().unwrap();
    runtime.abort();
}

#[tokio::test]
async fn cancelled_join_still_waits_for_inflight_http_handler() {
    let (client, _, runtime) = mock_runtime(0, 0).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let handler_entered = entered.clone();
    let handler_release = release.clone();
    let consumer = client
        .consumer(
            "group",
            WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
            [Subscription::new("orders")],
            move |_| {
                let entered = handler_entered.clone();
                let release = handler_release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(())
                }
            },
        )
        .await
        .unwrap();
    let url = consumer.webhook_url().to_owned();
    let request = tokio::spawn(async move {
        reqwest::Client::new()
            .post(url)
            .form(&[("content", "created"), ("topic", "orders")])
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    consumer.shutdown();
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), consumer.join())
                .await
                .is_err(),
            "join must keep waiting for the handler after cancellation"
        );
    }
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(3), consumer.join())
        .await
        .unwrap()
        .unwrap();
    request.await.unwrap();
    runtime.abort();
}

#[tokio::test]
async fn cancelled_join_then_drop_cancels_all_inflight_http_handlers() {
    let (client, _, runtime) = mock_runtime(0, 0).await;
    let (entered, mut running) = mpsc::unbounded_channel();
    let consumer = client
        .consumer(
            "group",
            WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
            [Subscription::new("orders")],
            move |_| {
                let entered = entered.clone();
                async move {
                    let (_alive, dropped) = tokio::sync::oneshot::channel::<()>();
                    entered.send(dropped).unwrap();
                    std::future::pending().await
                }
            },
        )
        .await
        .unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut requests = Vec::new();
    for _ in 0..2 {
        let request = http
            .post(consumer.webhook_url())
            .form(&[("content", "created"), ("topic", "orders")]);
        requests.push(tokio::spawn(request.send()));
    }
    let deadline = std::time::Duration::from_secs(3);
    let mut handlers = Vec::new();
    for _ in 0..2 {
        let dropped = tokio::time::timeout(deadline, running.recv())
            .await
            .unwrap()
            .unwrap();
        handlers.push(dropped);
    }
    consumer.shutdown();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), consumer.join())
            .await
            .is_err()
    );
    drop(consumer);
    for dropped in handlers {
        tokio::time::timeout(deadline, dropped)
            .await
            .expect("Drop must cancel in-flight handlers")
            .unwrap_err();
    }
    for request in requests {
        let response = tokio::time::timeout(deadline, request)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let reply: serde_json::Value = response.json().await.unwrap();
        assert_eq!(reply["retCode"], 2);
    }
    runtime.abort();
}

#[tokio::test]
async fn managed_consumer_shutdown_only_signals_local_tasks() {
    let (client, codes, runtime) = mock_runtime(0, 0).await;
    let consumer = client
        .consumer(
            "group",
            WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
            [Subscription::new("orders")],
            |_message| async { Ok(()) },
        )
        .await
        .unwrap();

    consumer.shutdown();
    consumer.join().await.unwrap();

    let codes = codes.lock().await.clone();
    assert!(codes.contains(&crate::common::status_code::RequestCode::SUBSCRIBE));
    assert!(
        !codes.contains(&crate::common::status_code::RequestCode::UNSUBSCRIBE),
        "shutdown must not perform remote cleanup; close owns that operation"
    );
    runtime.abort();
}

#[tokio::test]
async fn managed_startup_cleans_up_possible_registration_and_preserves_failures() {
    for failed_cleanup in [false, true] {
        // Runtime may register the client before reporting subscribe error 19.
        let (client, codes, runtime) = mock_runtime(19, usize::from(failed_cleanup)).await;
        let error = client
            .consumer(
                "group",
                WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
                [Subscription::new("orders")],
                |_| async { Ok(()) },
            )
            .await
            .err()
            .expect("subscribe failed");
        assert_eq!(&*codes.lock().await, &[206, 207]);
        match error {
            Error::Cleanup {
                operation,
                shutdown,
            } if failed_cleanup => {
                assert!(matches!(*operation, Error::Server { code: 19, .. }));
                assert!(matches!(*shutdown, Error::Server { code: 17, .. }));
            }
            Error::Server { code: 19, .. } if !failed_cleanup => {}
            other => panic!("unexpected startup error {other:?}"),
        }
        runtime.abort();
    }
}

#[tokio::test]
async fn registration_failure_stops_managed_server() {
    let (client, codes, runtime) = mock_runtime(7, 0).await;
    let address = available_address();
    let result = client
        .consumer(
            "group",
            WebhookOptions::new(address),
            [Subscription::new("orders")],
            |_message| async { Ok(()) },
        )
        .await;
    assert_eq!(
        &*codes.lock().await,
        &[206],
        "validation rejected before registration"
    );
    assert!(matches!(result, Err(Error::Server { .. })));
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
    runtime.abort();
}

#[tokio::test]
async fn cancelled_startup_releases_callback_server() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let runtime_address = listener.local_addr().unwrap();
    let (registration_tx, mut registration_rx) = mpsc::unbounded_channel();
    let runtime = tokio::spawn(async move {
        let app = Router::new().route(
            "/",
            post(move || {
                registration_tx.send(()).unwrap();
                std::future::pending::<&'static str>()
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    let endpoint = crate::config::Endpoint::new("127.0.0.1", runtime_address.port()).unwrap();
    let client = HttpClient::new(HttpConfig::new(endpoint)).unwrap();
    let address = available_address();
    let (handler_tx, mut handler_rx) = mpsc::unbounded_channel::<()>();
    let startup = tokio::spawn(async move {
        client
            .consumer(
                "group",
                WebhookOptions::new(address),
                [Subscription::new("orders")],
                move |_message| {
                    let _ = &handler_tx;
                    std::future::ready(Ok(()))
                },
            )
            .await
    });
    let timeout = std::time::Duration::from_secs(2);
    tokio::time::timeout(timeout, registration_rx.recv())
        .await
        .unwrap()
        .expect("registration must start before cancellation");
    assert!(std::net::TcpListener::bind(address).is_err());
    // Runtime can deliver before returning its subscription response.
    let url = format!("http://{address}/eventmesh/callback");
    assert_eq!(
        tokio::time::timeout(timeout, push_ack(&url, "orders"))
            .await
            .unwrap(),
        1
    );
    assert_eq!(push_ack(&url, "payments").await, 2);

    startup.abort();
    assert!(matches!(startup.await, Err(error) if error.is_cancelled()));

    assert!(tokio::time::timeout(timeout, handler_rx.recv())
        .await
        .expect("cancelled startup must drop its callback handler")
        .is_none());
    let _rebound = tokio::net::TcpListener::bind(address)
        .await
        .expect("cancelled startup must release its callback port");
    runtime.abort();
}

#[tokio::test]
async fn registration_keeps_its_url_and_rejects_changes_to_an_active_batch() {
    use crate::common::status_code::RequestCode;
    use crate::subscription::DeliveryMode;

    let (client, codes, runtime) = mock_runtime(0, 0).await;
    let url = "http://127.0.0.1:30001/orders";
    let registration = client.webhook_registration("consumer-group", url).unwrap();
    assert_eq!(registration.webhook_url(), url);
    let orders = Subscription::new("orders");
    registration.subscribe_all([orders.clone()]).await.unwrap();
    registration.subscribe_all([orders.clone()]).await.unwrap();
    assert!(matches!(
        registration
            .subscribe_all([orders.clone().with_delivery_mode(DeliveryMode::Broadcast)])
            .await,
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        registration
            .subscribe_all([orders.clone(), Subscription::new("payments")])
            .await,
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        registration
            .subscribe_all([Subscription::new("payments")])
            .await,
        Err(Error::Unsupported(_))
    ));
    assert_eq!(*codes.lock().await, [RequestCode::SUBSCRIBE]);

    registration.unsubscribe_all().await.unwrap();
    assert_eq!(registration.webhook_url(), url);
    registration.subscribe_all([orders.clone()]).await.unwrap();
    registration.close().await.unwrap();
    assert!(matches!(
        registration.subscribe_all([orders]).await,
        Err(Error::ChannelClosed(_))
    ));
    assert_eq!(
        *codes.lock().await,
        [
            RequestCode::SUBSCRIBE,
            RequestCode::UNSUBSCRIBE,
            RequestCode::SUBSCRIBE,
            RequestCode::UNSUBSCRIBE,
        ]
    );
    runtime.abort();
}

#[tokio::test]
async fn failed_startup_cancels_blocked_callback_and_requests_redelivery() {
    use crate::common::status_code::RequestCode;
    use std::time::Duration;
    use tokio::time::timeout;

    let limit = Duration::from_secs(2);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint =
        crate::config::Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let (operations, mut incoming) = mpsc::unbounded_channel();
    let entered = Arc::new(tokio::sync::Notify::new());
    let callback_entered = entered.clone();
    let app = Router::new().route(
        "/",
        post(
            move |headers: HeaderMap, Form(data): Form<HashMap<String, String>>| {
                let entered = entered.clone();
                let code = headers["code"].to_str().unwrap().parse::<i32>().unwrap();
                operations.send((code, data["url"].clone())).unwrap();
                async move {
                    match code {
                        RequestCode::SUBSCRIBE => {
                            entered.notified().await;
                            r#"{"retCode":19,"retMsg":"failure after registration"}"#
                        }
                        RequestCode::UNSUBSCRIBE => r#"{"retCode":0}"#,
                        _ => panic!("unexpected operation {code}"),
                    }
                }
            },
        ),
    );
    let runtime = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    // Simulate a bounded queue that the application reads once startup returns.
    let (tx, _rx) = mpsc::channel(1);
    tx.send("backlog").await.unwrap();
    let client = HttpClient::new(HttpConfig::new(endpoint)).unwrap();
    let startup = client.consumer(
        "group",
        WebhookOptions::new("127.0.0.1:0".parse().unwrap()),
        [Subscription::new("orders")],
        move |_| {
            let tx = tx.clone();
            let entered = callback_entered.clone();
            async move {
                entered.notify_one();
                tx.send("delivery").await.unwrap();
                Ok(())
            }
        },
    );
    let callback = async {
        let (subscribe, url) = incoming.recv().await.unwrap();
        assert_eq!(subscribe, RequestCode::SUBSCRIBE);
        assert_eq!(push_ack(&url, "orders").await, 2);
        assert_eq!(
            incoming.recv().await.unwrap(),
            (RequestCode::UNSUBSCRIBE, url)
        );
    };
    let (result, ()) = timeout(limit, async { tokio::join!(startup, callback) })
        .await
        .expect("failed registration waited for a blocked callback");
    assert!(matches!(
        result,
        Err(Error::Server { code: 19, message }) if message == "failure after registration"
    ));
    runtime.abort();
}
