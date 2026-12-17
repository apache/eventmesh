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

//! Cross-SDK gRPC, HTTP, and TCP interoperability with a Java SDK peer.

use std::{path::PathBuf, process::Command, sync::OnceLock, time::Duration};

use eventmesh::{DeliveryType, EventMeshMessage, GrpcStreamConsumer, Message, Subscription};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader, Lines},
    process::Command as TokioCommand,
};

use crate::{
    harness::{
        consumer_group, ensure_topic, grpc_channel, grpc_consumer_options, grpc_producer,
        http_producer, http_warm_topic, let_stream_settle, let_tcp_subscription_settle,
        serialize_tcp_e2e, tcp_client, tcp_producer, tcp_warm_topic, unique_topic,
        wait_for_client_group, wait_for_tcp_topic_listener, warm_topic,
    },
    require_runtime,
    runtime::webhook_host,
};

static PEER_JAR: OnceLock<PathBuf> = OnceLock::new();

fn java_peer_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("interop/java-peer")
}

fn peer_jar() -> &'static PathBuf {
    PEER_JAR.get_or_init(|| {
        let project = java_peer_dir();
        let output = Command::new("mvn")
            .current_dir(&project)
            .args(["--quiet", "--batch-mode", "-DskipTests", "package"])
            .output()
            .expect("run Maven for Java interop peer");
        assert!(
            output.status.success(),
            "build Java interop peer: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let jar = project.join("target/eventmesh-java-interop-peer.jar");
        assert!(
            jar.is_file(),
            "Java interop peer jar was not created at {}",
            jar.display()
        );
        jar
    })
}

async fn peer(operation: &str, topic: &str, argument: Option<&str>) -> tokio::process::Child {
    let mut command = TokioCommand::new("java");
    if let Some(classpath) = std::env::var_os("EVENTMESH_E2E_JAVA_CLASSPATH") {
        // The checkout peer uses the SDK and transitive dependencies from Gradle.
        // Keep the Maven release jar off this classpath, including on failure.
        command
            .arg("-cp")
            .arg(classpath)
            .arg("org.apache.eventmesh.interop.JavaInteropPeer");
    } else {
        command.arg("-jar").arg(peer_jar());
    }
    command.args([operation, crate::runtime::host(), topic]);
    if matches!(operation, "grpc-reply" | "tcp-reply") {
        command.stdin(std::process::Stdio::piped());
    }
    if let Some(argument) = argument {
        command.arg(argument);
    }
    command
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .expect("start Java SDK peer")
}

async fn wait_for_line<R: AsyncRead + Unpin>(lines: &mut Lines<BufReader<R>>, expected: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let line = tokio::time::timeout(remaining, lines.next_line())
            .await
            .expect("Java peer output timeout")
            .expect("read Java peer output")
            .expect("Java peer exited before expected output");
        if line == expected {
            return;
        }
    }
}

async fn assert_peer_success(child: &mut tokio::process::Child) {
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("Java peer exit timeout")
        .expect("wait Java peer");
    assert!(status.success(), "Java peer exited with {status}");
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_rust_publishes_to_java_consumer() {
    require_runtime!();
    grpc_native_to_java("from-rust-grpc", None).await;
    grpc_native_to_java(r#"{"id":42}"#, Some("application/json")).await;
}

async fn grpc_native_to_java(content: &str, content_type: Option<&str>) {
    let topic = unique_topic("interop-grpc-rust-java");
    ensure_topic(&topic).await;
    let mut child = peer("grpc-consume", &topic, None).await;
    let mut lines = BufReader::new(child.stdout.take().expect("peer stdout")).lines();
    wait_for_line(&mut lines, "INTEROP_READY").await;
    // Java's subscribe call returns before the Runtime registers the stream.
    wait_for_client_group("grpc", &format!("java-interop-{topic}-consumer"), true).await;
    let mut message = EventMeshMessage::builder().topic(&topic).content(content);
    if let Some(content_type) = content_type {
        message = message.data_content_type(content_type);
    }
    grpc_producer()
        .await
        .publish(Message::from(message.build().unwrap()))
        .await
        .expect("Rust gRPC publish");
    wait_for_line(&mut lines, &format!("INTEROP_RECEIVED={topic}\t{content}")).await;
    assert_peer_success(&mut child).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_java_publishes_to_rust_consumer() {
    require_runtime!();
    let topic = unique_topic("interop-grpc-java-rust");
    ensure_topic(&topic).await;
    let (_consumer, mut receiver) = warm_topic(&topic).await;
    let mut child = peer("grpc-publish", &topic, Some("from-java-grpc")).await;
    assert_peer_success(&mut child).await;
    let received = tokio::time::timeout(Duration::from_secs(20), receiver.recv())
        .await
        .expect("Rust gRPC receive timeout")
        .expect("Rust gRPC listener closed");
    assert_eq!(received.content(), "from-java-grpc");
}

async fn rust_reply(message: Message) -> eventmesh::Result<Message> {
    let request = message.into_event_mesh()?;
    let reply = EventMeshMessage::new(request.topic(), format!("rust-{}", request.content()))?;
    Ok(Message::from(reply))
}

async fn assert_java_request(operation: &str, topic: &str) {
    let mut child = peer(operation, topic, Some("ping-from-java")).await;
    let mut lines = BufReader::new(child.stdout.take().expect("peer stdout")).lines();
    wait_for_line(&mut lines, "INTEROP_REPLY=rust-ping-from-java").await;
    assert_peer_success(&mut child).await;
}

async fn assert_java_reply<R: AsyncRead + Unpin>(
    child: &mut tokio::process::Child,
    lines: &mut Lines<BufReader<R>>,
    topic: &str,
    reply: Message,
) {
    let reply = reply.into_event_mesh().expect("native Java reply");
    assert_eq!(reply.content(), "java-ping-from-rust");
    // Keep the listener open until Java has sent the reply and Rust has received it.
    drop(child.stdin.take());
    wait_for_line(lines, &format!("INTEROP_RECEIVED={topic}\tping-from-rust")).await;
    assert_peer_success(child).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_java_request_receives_rust_reply() {
    require_runtime!();
    let topic = unique_topic("interop-grpc-java-request");
    ensure_topic(&topic).await;
    let consumer = GrpcStreamConsumer::open_requests(
        grpc_channel().await,
        grpc_consumer_options(),
        [Subscription::new(&topic).with_delivery_type(DeliveryType::Sync)],
        rust_reply,
    )
    .await
    .expect("open Rust gRPC request handler");
    let_stream_settle().await;
    assert_java_request("grpc-request", &topic).await;
    consumer.shutdown();
    consumer.join().await.expect("join Rust gRPC consumer");
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_rust_request_receives_java_reply() {
    require_runtime!();
    let topic = unique_topic("interop-grpc-rust-request");
    ensure_topic(&topic).await;
    let mut child = peer("grpc-reply", &topic, None).await;
    let mut lines = BufReader::new(child.stdout.take().expect("peer stdout")).lines();
    wait_for_line(&mut lines, "INTEROP_READY").await;
    wait_for_client_group("grpc", &format!("java-interop-{topic}-consumer"), true).await;
    let_stream_settle().await;
    let reply = grpc_producer()
        .await
        .request_reply(
            EventMeshMessage::new(&topic, "ping-from-rust")
                .unwrap()
                .into(),
        )
        .await
        .expect("gRPC request to Java");
    assert_java_reply(&mut child, &mut lines, &topic, reply).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn http_rust_publishes_to_java_consumer() {
    require_runtime!();
    let topic = unique_topic("interop-http-rust-java");
    ensure_topic(&topic).await;
    let callback_host = webhook_host();
    let mut child = peer("http-consume", &topic, Some(&callback_host)).await;
    let mut lines = BufReader::new(child.stdout.take().expect("peer stdout")).lines();
    wait_for_line(&mut lines, "INTEROP_READY").await;
    let_stream_settle().await;
    http_producer()
        .publish(Message::from(
            EventMeshMessage::new(&topic, "from-rust-http").unwrap(),
        ))
        .await
        .expect("Rust HTTP publish");
    wait_for_line(
        &mut lines,
        &format!("INTEROP_RECEIVED={topic}\tfrom-rust-http"),
    )
    .await;
    assert_peer_success(&mut child).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn http_java_publishes_to_rust_consumer() {
    require_runtime!();
    let topic = unique_topic("interop-http-java-rust");
    ensure_topic(&topic).await;
    let (consumer, mut receiver) = http_warm_topic(&topic).await;
    let mut child = peer("http-publish", &topic, Some("from-java-http")).await;
    assert_peer_success(&mut child).await;
    let received = tokio::time::timeout(Duration::from_secs(20), receiver.recv())
        .await
        .expect("Rust HTTP receive timeout")
        .expect("Rust HTTP listener closed");
    assert_eq!(received.content(), "from-java-http");
    consumer.close().await.expect("close Rust HTTP consumer");
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_java_request_receives_rust_reply() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("interop-tcp-java-request");
    ensure_topic(&topic).await;
    let consumer = tcp_client()
        .request_consumer(consumer_group(), rust_reply)
        .await
        .expect("open Rust TCP request handler");
    consumer
        .subscribe(Subscription::new(&topic).with_delivery_type(DeliveryType::Sync))
        .await
        .expect("subscribe TCP request handler");
    wait_for_tcp_topic_listener(&topic, true).await;
    let_tcp_subscription_settle().await;
    assert_java_request("tcp-request", &topic).await;
    consumer.shutdown();
    consumer.join().await.expect("join Rust TCP consumer");
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_rust_request_receives_java_reply() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("interop-tcp-rust-request");
    ensure_topic(&topic).await;
    let mut child = peer("tcp-reply", &topic, None).await;
    let mut lines = BufReader::new(child.stdout.take().expect("peer stdout")).lines();
    wait_for_line(&mut lines, "INTEROP_READY").await;
    wait_for_tcp_topic_listener(&topic, true).await;
    let_tcp_subscription_settle().await;
    let producer = tcp_producer().await;
    let reply = producer
        .request_reply(
            EventMeshMessage::new(&topic, "ping-from-rust")
                .unwrap()
                .into(),
        )
        .await
        .expect("TCP request to Java");
    assert_java_reply(&mut child, &mut lines, &topic, reply).await;
    producer.shutdown();
    producer.join().await.expect("join TCP producer");
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_rust_publishes_to_java_consumer() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("interop-tcp-rust-java");
    ensure_topic(&topic).await;
    let mut child = peer("tcp-consume", &topic, None).await;
    let mut lines = BufReader::new(child.stdout.take().expect("peer stdout")).lines();
    wait_for_line(&mut lines, "INTEROP_READY").await;
    wait_for_tcp_topic_listener(&topic, true).await;
    let producer = tcp_producer().await;
    producer
        .publish(Message::from(
            EventMeshMessage::new(&topic, "from-rust-tcp").unwrap(),
        ))
        .await
        .expect("Rust TCP publish");
    wait_for_line(
        &mut lines,
        &format!("INTEROP_RECEIVED={topic}\tfrom-rust-tcp"),
    )
    .await;
    assert_peer_success(&mut child).await;
    producer.shutdown();
    producer.join().await.expect("join TCP producer");
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_java_publishes_to_rust_consumer() {
    let _tcp_e2e_guard = serialize_tcp_e2e().await;
    require_runtime!();
    let topic = unique_topic("interop-tcp-java-rust");
    ensure_topic(&topic).await;
    let (consumer, mut receiver) = tcp_warm_topic(&topic).await;
    let mut child = peer("tcp-publish", &topic, Some("from-java-tcp")).await;
    assert_peer_success(&mut child).await;
    let received = tokio::time::timeout(Duration::from_secs(20), receiver.recv())
        .await
        .expect("Rust TCP receive timeout")
        .expect("Rust TCP listener closed");
    assert_eq!(received.content(), "from-java-tcp");
    consumer.shutdown();
    consumer.join().await.expect("join Rust TCP consumer");
}
