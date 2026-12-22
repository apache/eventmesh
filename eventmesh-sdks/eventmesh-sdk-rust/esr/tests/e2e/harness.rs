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

//! v2 端到端测试共用的辅助工具。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eventmesh::{
    config::{
        Credentials, Endpoint, GrpcConfig, GrpcConsumerOptions, HttpConfig, Identity, TcpConfig,
    },
    grpc::{GrpcChannel, GrpcProducer, GrpcStreamConsumer},
    http::{HttpClient, HttpConsumer},
    message::{EventMeshMessage, Message},
    subscription::Subscription,
    tcp::{TcpClient, TcpConsumer, TcpProducer},
    webhook::{WebhookOptions, WebhookServer},
    NotificationHandler, Result,
};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::runtime::{
    ensure_runtime, host, webhook_host, ADMIN_PORT, GRPC_PORT, HTTP_PORT, TCP_PORT,
};

static SEQ: AtomicU64 = AtomicU64::new(0);
static IDENTITY_SEQ: AtomicU64 = AtomicU64::new(1);
static TCP_E2E_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 将访问共享 EventMesh/RocketMQ Runtime 的 TCP 端到端用例串行化。
///
/// 虽然唯一 Topic 能隔离消息数据，但并发发起的 TCP 订阅仍然会在 Runtime 的异步路由刷新
/// 和 RocketMQ Rebalance 周期中互相竞争。整个测试用例执行期间都需要持有该锁守卫。
pub(crate) async fn serialize_tcp_e2e() -> tokio::sync::MutexGuard<'static, ()> {
    TCP_E2E_LOCK.lock().await
}

pub(crate) fn unique_topic(scope: &str) -> String {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("e2e-{scope}-{ts}-{n}")
}

fn identity() -> Identity {
    let identity_id = IDENTITY_SEQ.fetch_add(1, Ordering::Relaxed);
    let third_octet = (identity_id / 254) % 256;
    let fourth_octet = identity_id % 254 + 1;
    Identity::default()
        .with_env("env")
        .with_idc("idc")
        .with_system("sys")
        // 198.18.0.0/15 是基准测试专用保留网段。这里的 IP 只用作逻辑上的
        // gRPC 订阅者标识，不会被当成实际路由地址。
        .with_ip(format!("198.18.{third_octet}.{fourth_octet}"))
}

fn credentials() -> Credentials {
    Credentials::new().with_basic("eventmesh", "eventmesh")
}

pub(crate) fn producer_group() -> String {
    unique_topic("producer-group")
}

pub(crate) fn consumer_group() -> String {
    unique_topic("consumer-group")
}

pub(crate) fn grpc_consumer_options() -> GrpcConsumerOptions {
    GrpcConsumerOptions::new(unique_topic("consumer-group"))
}

pub(crate) async fn grpc_channel() -> GrpcChannel {
    let endpoint = Endpoint::new(host(), GRPC_PORT).expect("valid gRPC endpoint");
    GrpcChannel::connect(
        GrpcConfig::new(endpoint)
            .with_identity(identity())
            .with_credentials(credentials()),
    )
    .await
    .expect("build gRPC client")
}

pub(crate) async fn grpc_producer() -> GrpcProducer {
    GrpcProducer::new(grpc_channel().await, producer_group()).expect("build gRPC producer")
}

pub(crate) fn http_client() -> HttpClient {
    let endpoint = Endpoint::new(host(), HTTP_PORT).expect("valid HTTP endpoint");
    HttpClient::new(
        HttpConfig::new(endpoint)
            .with_identity(identity())
            .with_credentials(credentials()),
    )
    .expect("build HTTP client")
}

pub(crate) fn http_producer() -> eventmesh::http::HttpProducer {
    http_client()
        .producer(producer_group())
        .expect("build HTTP producer")
}

pub(crate) fn tcp_client() -> TcpClient {
    tcp_client_with_system("sys")
}

pub(crate) fn tcp_client_with_system(system: &str) -> TcpClient {
    let endpoint = Endpoint::new(host(), TCP_PORT).expect("valid TCP endpoint");
    TcpClient::new(
        TcpConfig::new(endpoint)
            .with_identity(identity().with_system(system))
            .with_credentials(credentials()),
    )
    .expect("build TCP client")
}

pub(crate) async fn tcp_producer() -> TcpProducer {
    tcp_client()
        .producer(producer_group())
        .await
        .expect("build TCP producer")
}

pub(crate) async fn ensure_topic(topic: &str) {
    assert!(ensure_runtime(), "ensure_runtime() must be called first");
    let url = format!("http://{}:{ADMIN_PORT}/topic", host());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("reqwest client");

    for attempt in 0..5u8 {
        let result = client.post(&url).form(&[("name", topic)]).send().await;
        match result {
            Ok(response) if response.status().is_success() || response.status().as_u16() == 409 => {
                break;
            }
            Ok(response) => debug!(%topic, status = %response.status(), "ensure_topic response"),
            Err(error) => warn!(%topic, attempt, "ensure_topic error: {error}"),
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // RocketMQ 的管理接口会先更新 Broker，之后新路由才会同步到 NameServer 可见。
    // 如果在同步窗口期内就启动消费者，日志里会报 "topic not exist"，而且在短 E2E 超时内
    // 可能不会再次触发 Rebalance。
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(response) = client.get(&url).send().await {
            if let Ok(topics) = response.json::<Vec<serde_json::Value>>().await {
                if topics
                    .iter()
                    .any(|entry| entry.get("name").and_then(|name| name.as_str()) == Some(topic))
                {
                    return;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "topic {topic:?} was not visible through EventMesh admin within 15s"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 通过 Runtime 管理接口优雅断开 HELLO 阶段 `subsystem` 匹配的 TCP 会话。
/// 这条路径和运维侧踢客户端下线走的是同一套服务端断开逻辑，同时无需重启共享的
/// Runtime 容器。
pub(crate) async fn reject_tcp_subsystem(subsystem: &str) {
    let url = format!(
        "http://{}:{ADMIN_PORT}/clientManage/rejectClientBySubSystem",
        host()
    );
    let response = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("reqwest client")
        .get(url)
        .query(&[("subsystem", subsystem)])
        .send()
        .await
        .expect("reject TCP subsystem through Runtime admin API");
    assert!(
        response.status().is_success(),
        "reject TCP subsystem status"
    );
    let body = response.text().await.expect("reject TCP subsystem body");
    assert!(
        body.contains("success!") && !body.contains("no session had been closed"),
        "Runtime did not find the test TCP sessions: {body}"
    );
}

pub(crate) async fn let_stream_settle() {
    tokio::time::sleep(Duration::from_millis(800)).await;
}

/// TCP Runtime 会在底层的 RocketMQ Push Consumer 完成路由刷新并上报新订阅心跳之前，
/// 就先返回 `SUBSCRIBE_REQUEST` 的确认。由于路由刷新和 Rebalance 各自按独立的定时周期
/// 执行，发布测试消息前需要给两者都留足生效时间。
pub(crate) async fn let_tcp_subscription_settle() {
    tokio::time::sleep(Duration::from_secs(45)).await;
}

/// 轮询 Runtime 对应协议的客户端列表，直到 `group` 出现或消失。
/// 尽管当前管理接口的响应里不带 Topic 字段，但每个 E2E 用例都使用全局唯一的消费组名，
/// 因此足以明确断言服务端的订阅状态。
pub(crate) async fn wait_for_client_group(protocol: &str, group: &str, expected: bool) {
    let path = match protocol {
        "http" => "/client/http",
        "grpc" => "/client/grpc",
        other => panic!("unsupported admin client protocol {other:?}"),
    };
    let url = format!("http://{}:{ADMIN_PORT}{path}", host());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("reqwest client");
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last_groups = Vec::new();

    loop {
        if let Ok(response) = client.get(&url).send().await {
            if response.status().is_success() {
                if let Ok(entries) = response.json::<Vec<serde_json::Value>>().await {
                    last_groups = entries
                        .iter()
                        .filter_map(|entry| entry.get("group").and_then(serde_json::Value::as_str))
                        .map(str::to_owned)
                        .collect();
                    let present = last_groups.iter().any(|candidate| candidate == group);
                    if present == expected {
                        return;
                    }
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "Runtime admin {path} did not report consumer group {group:?} as {} within 15s; \
             last groups: {last_groups:?}",
            if expected { "present" } else { "absent" }
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 单 TCP 会话用例在发消息前，先确认该会话是否已登记在监听列表里。
pub(crate) async fn wait_for_tcp_topic_listener(topic: &str, expected: bool) {
    wait_for_tcp_session_count(topic, usize::from(expected)).await;
}

/// 轮询 Runtime 的 TCP Topic 监听列表，检查该消费组下处于监听状态的会话总数。
pub(crate) async fn wait_for_tcp_session_count(topic: &str, expected: usize) {
    let url = format!(
        "http://{}:{ADMIN_PORT}/clientManage/showListenClientByTopic",
        host()
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("reqwest client");
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut last_body = String::new();

    loop {
        if let Ok(response) = client.get(&url).query(&[("topic", topic)]).send().await {
            if response.status().is_success() {
                if let Ok(body) = response.text().await {
                    let count = body.lines().filter(|line| line.starts_with("pid=")).count();
                    let matches = if expected == 0 {
                        body.trim().is_empty()
                    } else {
                        count == expected
                    };
                    last_body = body;
                    if matches {
                        return;
                    }
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected} listening sessions for {topic}, got: {last_body:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub(crate) async fn warm_topic(
    topic: &str,
) -> (
    GrpcStreamConsumer,
    mpsc::UnboundedReceiver<EventMeshMessage>,
) {
    warm_topic_as(topic, unique_topic("consumer-group")).await
}

pub(crate) async fn warm_topic_as(
    topic: &str,
    consumer_group: String,
) -> (
    GrpcStreamConsumer,
    mpsc::UnboundedReceiver<EventMeshMessage>,
) {
    let (listener, receiver) = CollectingListener::new();
    let consumer = GrpcStreamConsumer::open(
        grpc_channel().await,
        GrpcConsumerOptions::new(consumer_group),
        [Subscription::new(topic)],
        listener,
    )
    .await
    .expect("open gRPC stream consumer");
    let_stream_settle().await;
    (consumer, receiver)
}

pub(crate) fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("0.0.0.0:0").expect("bind port probe");
    let port = listener.local_addr().expect("probe local address").port();
    drop(listener);
    port
}

async fn wait_for_listen(address: SocketAddr, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            panic!("webhook server at {address} did not start within {timeout:?}");
        }
        if TcpStream::connect(address).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 独立的 SDK Webhook 服务端，供自行管理订阅注册生命周期的传输层（尤其是 gRPC Webhook 消费者）使用。
pub(crate) struct WebhookServerHandle {
    webhook_url: String,
    server_task: JoinHandle<()>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl WebhookServerHandle {
    pub(crate) fn webhook_url(&self) -> &str {
        &self.webhook_url
    }
}

impl Drop for WebhookServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        self.server_task.abort();
    }
}

pub(crate) async fn start_webhook_server() -> (
    WebhookServerHandle,
    mpsc::UnboundedReceiver<EventMeshMessage>,
) {
    let (listener, receiver) = CollectingListener::new();
    let port = free_port();
    let bind_address: SocketAddr = format!("0.0.0.0:{port}").parse().expect("webhook address");
    let url = format!("http://{}:{port}/eventmesh/callback", webhook_host());
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let server = WebhookServer::bind(bind_address, listener)
        .await
        .expect("bind webhook server")
        .with_advertise_url(url.clone())
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
    let server_task = tokio::spawn(async move {
        if let Err(error) = server.await {
            warn!(%error, "webhook server exited with error");
        }
    });
    wait_for_listen(bind_address, Duration::from_secs(5)).await;
    (
        WebhookServerHandle {
            webhook_url: url,
            server_task,
            shutdown_tx: Some(shutdown_tx),
        },
        receiver,
    )
}

pub(crate) async fn http_warm_topic(
    topic: &str,
) -> (HttpConsumer, mpsc::UnboundedReceiver<EventMeshMessage>) {
    http_warm_topic_as(topic, unique_topic("consumer-group")).await
}

pub(crate) async fn http_warm_topic_as(
    topic: &str,
    consumer_group: String,
) -> (HttpConsumer, mpsc::UnboundedReceiver<EventMeshMessage>) {
    assert!(ensure_runtime(), "ensure_runtime() must be called first");
    let (listener, receiver) = CollectingListener::new();
    let port = free_port();
    let bind_address: SocketAddr = format!("0.0.0.0:{port}").parse().expect("webhook address");
    let url = format!("http://{}:{port}/eventmesh/callback", webhook_host());
    let consumer = http_client()
        .consumer(
            consumer_group,
            WebhookOptions::new(bind_address).with_advertise_url(url),
            [Subscription::new(topic)],
            listener,
        )
        .await
        .expect("open HTTP consumer");
    let_stream_settle().await;

    (consumer, receiver)
}

pub(crate) async fn tcp_warm_topic(
    topic: &str,
) -> (TcpConsumer, mpsc::UnboundedReceiver<EventMeshMessage>) {
    assert!(ensure_runtime(), "ensure_runtime() must be called first");
    let (listener, receiver) = CollectingListener::new();
    let consumer = tcp_client()
        .consumer(consumer_group(), listener)
        .await
        .expect("open TCP consumer");
    consumer
        .subscribe(Subscription::new(topic))
        .await
        .expect("subscribe TCP consumer");
    let_tcp_subscription_settle().await;
    (consumer, receiver)
}

pub(crate) struct CollectingListener {
    tx: mpsc::UnboundedSender<EventMeshMessage>,
}

impl CollectingListener {
    pub(crate) fn new() -> (Self, mpsc::UnboundedReceiver<EventMeshMessage>) {
        let (tx, receiver) = mpsc::unbounded_channel();
        (Self { tx }, receiver)
    }
}

impl NotificationHandler for CollectingListener {
    async fn notify(&self, message: Message) -> Result<()> {
        let message = message.into_event_mesh()?;
        let _ = self.tx.send(message);
        Ok(())
    }
}

pub(crate) async fn reply_to_ping(message: Message) -> Result<Message> {
    let request = message.into_event_mesh()?;
    assert_eq!(request.get_prop("tenant"), Some("alpha"));
    assert_eq!(request.get_prop("url"), Some("/ping"));
    Ok(EventMeshMessage::new(request.topic(), "pong")?
        .with_property("url", "/pong")?
        .into())
}
