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

//! 各传输层客户端的配置类型定义。

use std::sync::Arc;
use std::time::Duration;

use crate::error::{Error, Result};

/// 三种传输协议共用的默认心跳间隔（与 Java SDK 保持一致）。
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
/// 短耗时 gRPC 请求的默认超时时间。
pub const DEFAULT_GRPC_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// HTTP 请求的默认超时时间。
pub const DEFAULT_HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// TCP 请求/响应操作的默认超时时间。
pub const DEFAULT_TCP_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// 建立 TCP Socket 连接的默认超时时间（与 Java TCP 客户端一致）。
pub const DEFAULT_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// TCP 协议控制指令（如 `HELLO`、订阅/退订命令）等待响应的默认超时时间。
pub const DEFAULT_TCP_CONTROL_TIMEOUT: Duration = Duration::from_secs(20);

/// 经过合法性校验的 EventMesh 服务端地址（主机 + 端口）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Endpoint {
    host: String,
    port: u16,
    weight: u32,
}

impl Endpoint {
    /// 根据 ASCII 主机名或 IP 字面量以及非零端口构造节点地址。
    /// 国际化域名请使用 ASCII（Punycode）形式。
    pub fn new(host: impl Into<String>, port: u16) -> Result<Self> {
        let host = host.into();
        if host.trim().is_empty() {
            return Err(Error::Config("endpoint host must not be empty".into()));
        }
        if host.contains(':') {
            let literal = host
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .unwrap_or(&host);
            if literal.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(Error::Config(
                    "endpoint host containing ':' must be a valid IPv6 literal".into(),
                ));
            }
        } else if host
            .strip_suffix('.')
            .unwrap_or(&host)
            .split('.')
            .any(|label| {
                label.is_empty()
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
        {
            // 防止 URL 解析器把 host 误解析成用户信息、路径或转义后的 authority；
            // 同时允许容器名中常见的下划线 `_`。
            return Err(Error::Config("invalid endpoint host name".into()));
        }
        if port == 0 {
            return Err(Error::Config("endpoint port must not be zero".into()));
        }
        Ok(Self {
            host,
            port,
            weight: 1,
        })
    }

    /// 返回节点主机名或 IP。
    pub fn host(&self) -> &str {
        &self.host
    }

    /// 返回节点端口号。
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// 返回一个设置了非零 HTTP 负载均衡权重的新副本。
    pub fn with_weight(mut self, weight: u32) -> Result<Self> {
        if weight == 0 {
            return Err(Error::Config(
                "endpoint weight must be greater than zero".into(),
            ));
        }
        self.weight = weight;
        Ok(self)
    }

    /// 返回 HTTP 负载均衡权重。
    pub const fn weight(&self) -> u32 {
        self.weight
    }

    /// 格式化为 URL authority 字符串（IPv6 字面量会自动加上方括号）。
    pub fn authority(&self) -> String {
        format!("{}:{}", self.authority_host(), self.port)
    }

    /// 格式化用于拼接 authority 的主机部分，为裸 IPv6 字面量补上方括号。
    pub(crate) fn authority_host(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }
}

/// 非空的 HTTP 节点地址集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointSet(Arc<[Endpoint]>);

impl From<Endpoint> for EndpointSet {
    fn from(endpoint: Endpoint) -> Self {
        Self(Arc::new([endpoint]))
    }
}

impl EndpointSet {
    /// 构造非空的节点集合。
    pub fn new(endpoints: impl IntoIterator<Item = Endpoint>) -> Result<Self> {
        let endpoints: Vec<_> = endpoints.into_iter().collect();
        if endpoints.is_empty() {
            return Err(Error::Config("at least one endpoint is required".into()));
        }
        Ok(Self(endpoints.into()))
    }

    /// 返回集合内所有节点的切片引用。
    pub fn endpoints(&self) -> &[Endpoint] {
        &self.0
    }
}

/// 提供给 EventMesh 的鉴权凭据。
#[derive(Clone, Default, PartialEq, Eq)]
#[must_use]
pub struct Credentials {
    username: Option<String>,
    password: Option<String>,
    token: Option<String>,
}

impl Credentials {
    /// 创建一个空的鉴权凭据。
    pub const fn new() -> Self {
        Self {
            username: None,
            password: None,
            token: None,
        }
    }

    /// 配置用户名和密码鉴权。
    ///
    /// 注意：Runtime 1.12 可能会把 gRPC 和 HTTP 请求里的密码写入存储事件并随下游投递传出。
    /// 在未启用鉴权的环境下，请使用非敏感的占位符。
    pub fn with_basic(mut self, username: impl Into<String>, password: impl Into<String>) -> Self {
        self.username = Some(username.into());
        self.password = Some(password.into());
        self
    }

    /// 设置 TCP `HELLO` token 或 HTTP `token` 请求头。
    /// gRPC 会拒绝非空 token，因为 Runtime 会把它当作事件数据向外转发。
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    #[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
    pub(crate) fn username(&self) -> &str {
        self.username.as_deref().unwrap_or_default()
    }

    #[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
    pub(crate) fn password(&self) -> &str {
        self.password.as_deref().unwrap_or_default()
    }

    #[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
    pub(crate) fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("token", &self.token.as_ref().map(|_| "***"))
            .finish()
    }
}

/// 随 EventMesh 请求一同上报的客户端身份信息。
///
/// 可以在建立连接前通过客户端配置对象查看和校验这些字段。
///
/// ```
/// use eventmesh::config::{Endpoint, GrpcConfig, Identity};
///
/// let identity = Identity::default()
///     .with_env("prod")
///     .with_idc("east")
///     .with_system("orders")
///     .with_process_id("0042")
///     .with_ip("192.0.2.1");
/// let config = GrpcConfig::new(Endpoint::new("localhost", 10_205)?).with_identity(identity);
/// let identity = config.identity();
/// assert_eq!(identity.env(), "prod");
/// assert_eq!(identity.idc(), "east");
/// assert_eq!(identity.system(), "orders");
/// assert_eq!(identity.process_id(), "0042");
/// assert_eq!(identity.ip(), "192.0.2.1");
/// # Ok::<(), eventmesh::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Identity {
    env: String,
    idc: String,
    system: String,
    process_id: String,
    ip: String,
}

impl Default for Identity {
    fn default() -> Self {
        Self {
            env: "env".into(),
            idc: "default".into(),
            system: "sys".into(),
            process_id: std::process::id().to_string(),
            ip: crate::common::local_ip_v4(),
        }
    }
}

impl Identity {
    /// 设置 EventMesh 环境标识（`env`）。
    pub fn with_env(mut self, env: impl Into<String>) -> Self {
        self.env = env.into();
        self
    }

    /// 设置机房/数据中心标识（`idc`）。
    pub fn with_idc(mut self, idc: impl Into<String>) -> Self {
        self.idc = idc.into();
        self
    }

    /// 设置调用方系统/应用标识（`sys`）。
    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = system.into();
        self
    }

    /// 覆盖上报给 EventMesh 的进程 ID（PID）。
    ///
    /// HTTP 和 gRPC 要求该值为非空纯 ASCII 数字串，并会保留前导零；
    /// TCP `HELLO` 帧则要求其可解析为有符号 32 位整数。非法 PID 会在构造客户端时返回 [`crate::Error::Config`]。
    pub fn with_process_id(mut self, process_id: impl Into<String>) -> Self {
        self.process_id = process_id.into();
        self
    }

    /// 覆盖向 EventMesh 通告的客户端 IP。
    ///
    /// EventMesh 会把该值与 PID 组合起来区分不同的 gRPC 流订阅者，它不必是本地真实绑定的网卡地址。
    pub fn with_ip(mut self, ip: impl Into<String>) -> Self {
        self.ip = ip.into();
        self
    }

    /// 返回 EventMesh 环境标识。
    pub fn env(&self) -> &str {
        &self.env
    }

    /// 返回机房/数据中心标识。
    pub fn idc(&self) -> &str {
        &self.idc
    }

    /// 返回调用方系统或应用名称。
    pub fn system(&self) -> &str {
        &self.system
    }

    /// 返回已配置的进程 ID（含前导零）。
    pub fn process_id(&self) -> &str {
        &self.process_id
    }

    /// 返回向 EventMesh 通告的客户端 IP。
    pub fn ip(&self) -> &str {
        &self.ip
    }

    #[cfg(any(feature = "grpc", feature = "http-client"))]
    fn validate_decimal_pid(&self) -> Result<()> {
        if self.process_id.is_empty() || !self.process_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Config(
                "HTTP and gRPC process IDs must contain only decimal digits".into(),
            ));
        }
        Ok(())
    }
}

/// gRPC 流式消费者角色的可选配置。
///
/// 与 HTTP Webhook 投递和串行 TCP 接收循环不同，gRPC 流式消费支持显式限制并发执行的回调数量。
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct GrpcConsumerOptions {
    group: String,
    reply_producer_group: String,
    json_text_fallback: bool,
    max_concurrent_handlers: usize,
}

impl GrpcConsumerOptions {
    /// 为指定消费组 `group` 创建配置，默认串行执行消息回调（并发度为 1）。
    pub fn new(group: impl Into<String>) -> Self {
        Self {
            group: group.into(),
            reply_producer_group: "DefaultProducerGroup".into(),
            json_text_fallback: false,
            max_concurrent_handlers: 1,
        }
    }

    /// 设置此流发送业务回复时使用的生产者组名。
    /// 默认与 Java SDK 一致为 `DefaultProducerGroup`（与原请求携带的组名无关）；
    /// 纯通知模式的流会忽略此配置。
    pub fn with_reply_producer_group(mut self, group: impl Into<String>) -> Self {
        self.reply_producer_group = group.into();
        self
    }

    /// 允许在 CloudEvent 流式投递中兼容非合法 JSON 的纯文本内容。
    ///
    /// 启用 `cloud_events` 时，某些 Java 对端会把普通文本标成 JSON 的 content type 发送。
    /// 开启此项后，解析失败的 JSON 文本会降级为 `cloudevents::Data::String` 并保留原始 content type；
    /// 合法 JSON 仍正常按 JSON 解码。默认关闭，且开启后不会放宽出站发送时的校验。
    #[cfg(feature = "cloud_events")]
    pub fn with_json_text_fallback(mut self, enabled: bool) -> Self {
        self.json_text_fallback = enabled;
        self
    }

    #[cfg(feature = "grpc")]
    pub(crate) fn reply_producer_group(&self) -> &str {
        &self.reply_producer_group
    }

    #[cfg(feature = "grpc")]
    pub(crate) const fn json_text_fallback(&self) -> bool {
        self.json_text_fallback
    }

    /// 设置允许同时运行的最大回调并发数 `max_concurrent_handlers`。
    pub fn with_max_concurrent_handlers(mut self, max_concurrent_handlers: usize) -> Self {
        self.max_concurrent_handlers = max_concurrent_handlers;
        self
    }

    #[cfg(feature = "grpc")]
    pub(crate) fn group(&self) -> &str {
        &self.group
    }

    #[cfg(feature = "grpc")]
    pub(crate) const fn max_concurrent_handlers(&self) -> usize {
        self.max_concurrent_handlers
    }

    #[cfg(feature = "grpc")]
    pub(crate) fn validate(&self, replies: bool) -> Result<()> {
        validate_group("consumer", &self.group)?;
        if replies {
            validate_group("reply producer", &self.reply_producer_group)?;
        }
        if self.max_concurrent_handlers == 0 {
            return Err(Error::Config(
                "gRPC max concurrent handlers must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

/// HTTP 节点负载均衡策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoadBalance {
    /// 随机选择一个节点。
    #[default]
    Random,
    /// 按配置的节点权重随机选择。
    WeightedRandom,
    /// 平滑加权轮询（Smooth Weighted Round-Robin）。
    WeightedRoundRobin,
}

/// gRPC 客户端配置。
#[derive(Debug, Clone)]
#[must_use]
pub struct GrpcConfig {
    endpoint: Endpoint,
    request_timeout: Duration,
    max_decoding_message_size: usize,
    heartbeat_interval: Duration,
    identity: Identity,
    credentials: Credentials,
}

impl GrpcConfig {
    /// 为指定 `endpoint` 构建 gRPC 配置。
    ///
    /// 默认沿用 Java SDK 的 `username` / `passwd`：即使服务端未开启鉴权，Runtime 依然要求
    /// gRPC 请求携带非空凭据。在开启鉴权的环境中请通过 [`with_credentials`](Self::with_credentials)
    /// 覆盖（其他协议默认不填充凭据）。
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            request_timeout: DEFAULT_GRPC_REQUEST_TIMEOUT,
            max_decoding_message_size: 8 * 1024 * 1024,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            identity: Identity::default(),
            credentials: Credentials::new().with_basic("username", "passwd"),
        }
    }

    /// 设置单次请求的超时时间。
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// 限制每条入站 gRPC 消息的最大字节数（默认 8 MiB）。
    ///
    /// 该上限覆盖整个 Protobuf 信封（包括 Runtime 和存储插件附加的元数据），同时作用于流式投递
    /// 以及一元 RPC 响应（含业务回复）。超限的一元响应会返回 gRPC `OUT_OF_RANGE`（状态码 11）；
    /// 超限的流式投递会在派发回调前直接中断流，并通过消费者的 `join()` 上报错误。
    pub fn with_max_decoding_message_size(mut self, bytes: usize) -> Self {
        self.max_decoding_message_size = bytes;
        self
    }

    /// 设置此 channel 上流式消费者与 Webhook 消费者的心跳周期。
    ///
    /// 默认 30 秒，首次心跳会在 10 秒或一个周期（取较短者）后触发。请配置小于 Runtime 会话过期
    /// 时间的非零间隔，并给网络抖动与调度延迟留出余量。
    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    /// 覆盖请求携带的客户端身份信息。
    pub fn with_identity(mut self, identity: Identity) -> Self {
        self.identity = identity;
        self
    }

    /// 设置鉴权凭据。
    pub fn with_credentials(mut self, credentials: Credentials) -> Self {
        self.credentials = credentials;
        self
    }

    /// 返回配置的服务端节点地址。
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// 返回实际生效的请求超时时间（包含协议默认值）。
    pub const fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// 返回单条入站 gRPC 消息的最大解码字节数。
    pub const fn max_decoding_message_size(&self) -> usize {
        self.max_decoding_message_size
    }

    /// 返回 gRPC 订阅心跳间隔。
    pub const fn heartbeat_interval(&self) -> Duration {
        self.heartbeat_interval
    }

    /// 返回客户端身份信息。
    pub const fn identity(&self) -> &Identity {
        &self.identity
    }

    /// 返回鉴权凭据。
    pub const fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    #[cfg(feature = "grpc")]
    pub(crate) fn validate(&self) -> Result<()> {
        if self
            .credentials
            .token()
            .is_some_and(|token| !token.is_empty())
        {
            return Err(Error::Config(
                "gRPC does not support token authentication".into(),
            ));
        }
        self.identity.validate_decimal_pid()?;
        validate_non_zero_duration("gRPC heartbeat interval", self.heartbeat_interval)?;
        validate_non_zero_duration("request timeout", self.request_timeout)
    }
}

/// HTTP 客户端配置。
#[derive(Debug, Clone)]
#[must_use]
pub struct HttpConfig {
    endpoints: EndpointSet,
    load_balance: LoadBalance,
    request_timeout: Duration,
    identity: Identity,
    credentials: Credentials,
    use_tls: bool,
    proxy_from_env: bool,
    publish_connection_reuse: bool,
}

impl HttpConfig {
    /// 传入单个 [`Endpoint`] 或非空的 [`EndpointSet`]（用于多节点负载均衡）创建配置。
    pub fn new(endpoints: impl Into<EndpointSet>) -> Self {
        Self {
            endpoints: endpoints.into(),
            load_balance: LoadBalance::Random,
            request_timeout: DEFAULT_HTTP_REQUEST_TIMEOUT,
            identity: Identity::default(),
            credentials: Credentials::default(),
            use_tls: false,
            proxy_from_env: false,
            publish_connection_reuse: true,
        }
    }

    /// 设置节点负载均衡策略。
    pub fn with_load_balance(mut self, load_balance: LoadBalance) -> Self {
        self.load_balance = load_balance;
        self
    }

    /// 设置单次 HTTP 请求的超时时间。
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// 覆盖请求携带的客户端身份信息。
    pub fn with_identity(mut self, identity: Identity) -> Self {
        self.identity = identity;
        self
    }

    /// 设置鉴权凭据。
    pub fn with_credentials(mut self, credentials: Credentials) -> Self {
        self.credentials = credentials;
        self
    }

    /// 启用 HTTPS。
    pub fn with_tls(mut self) -> Self {
        self.use_tls = true;
        self
    }

    /// 控制 HTTP 请求是否读取环境变量中的代理配置。
    ///
    /// 默认关闭，以保持与 Java SDK 一致的直连行为；开启后 reqwest 会遵循
    /// `HTTP_PROXY`、`HTTPS_PROXY`、`NO_PROXY` 等环境变量。
    pub fn with_proxy_from_env(mut self, enabled: bool) -> Self {
        self.proxy_from_env = enabled;
        self
    }

    /// 控制 HTTP 发布请求是否复用连接（默认开启）。
    ///
    /// 当底层存储回调可能同步完成时（例如 Runtime 1.12.0 的 standalone 与 RabbitMQ 插件），
    /// 请关闭连接复用，否则服务端可能返回重复响应并被误认作同一条连接上下一次发布的结果。
    /// 订阅、退订和心跳请求始终使用独立的新连接。
    ///
    /// ```
    /// use eventmesh::config::{Endpoint, HttpConfig};
    ///
    /// let config = HttpConfig::new(Endpoint::new("localhost", 10105)?);
    /// assert!(config.publish_connection_reuse());
    /// let config = config.with_publish_connection_reuse(false);
    /// assert!(!config.publish_connection_reuse());
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn with_publish_connection_reuse(mut self, enabled: bool) -> Self {
        self.publish_connection_reuse = enabled;
        self
    }

    /// 返回配置的节点集合。
    pub const fn endpoints(&self) -> &EndpointSet {
        &self.endpoints
    }

    /// 返回节点负载均衡策略。
    pub const fn load_balance(&self) -> LoadBalance {
        self.load_balance
    }

    /// 返回实际生效的请求超时时间（包含协议默认值）。
    pub const fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// 返回客户端身份信息。
    pub const fn identity(&self) -> &Identity {
        &self.identity
    }

    /// 返回鉴权凭据。
    pub const fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// 返回是否启用了 HTTPS。
    pub const fn tls_enabled(&self) -> bool {
        self.use_tls
    }

    /// 返回是否从进程环境变量读取代理配置。
    pub const fn proxy_from_env(&self) -> bool {
        self.proxy_from_env
    }

    /// 返回 HTTP 发布请求是否允许连接复用。
    pub const fn publish_connection_reuse(&self) -> bool {
        self.publish_connection_reuse
    }

    #[cfg(feature = "http-client")]
    pub(crate) fn validate(&self) -> Result<()> {
        self.identity.validate_decimal_pid()?;
        validate_non_zero_duration("request timeout", self.request_timeout)
    }
}

/// TCP 断线重连策略配置。
#[derive(Debug, Clone)]
#[must_use]
pub struct ReconnectPolicy {
    max_retries: usize,
    initial_backoff: Duration,
    max_backoff: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            max_retries: usize::MAX,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
        }
    }
}

impl ReconnectPolicy {
    /// 设置最大重连次数。设为 `0` 表示关闭自动重连（此时忽略两个 Backoff 参数），
    /// 默认值为 `usize::MAX`（持续重试）。
    ///
    /// 对于生产者，只要 `HELLO` 握手成功就会重置重试计数与 Backoff；
    /// 对于消费者，必须等所有订阅重放完毕且收到成功的 `LISTEN` 响应后才会重置——
    /// 如果在重放订阅期间连接断开，也会计作一次重试。
    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// 设置首次重连前的等待延迟。
    pub fn with_initial_backoff(mut self, initial_backoff: Duration) -> Self {
        self.initial_backoff = initial_backoff;
        self
    }

    /// 设置指数退避（Backoff）的上限时长。
    pub fn with_max_backoff(mut self, max_backoff: Duration) -> Self {
        self.max_backoff = max_backoff;
        self
    }

    /// 返回最大重连次数；若为 `0` 表示已关闭自动重连。
    pub const fn max_retries(&self) -> usize {
        self.max_retries
    }

    /// 返回初始重连延迟。
    pub const fn initial_backoff(&self) -> Duration {
        self.initial_backoff
    }

    /// 返回最大重连延迟。
    pub const fn max_backoff(&self) -> Duration {
        self.max_backoff
    }

    #[cfg(feature = "tcp")]
    fn validate(&self) -> Result<()> {
        if self.max_retries == 0 {
            return Ok(());
        }
        validate_non_zero_duration("TCP reconnect initial backoff", self.initial_backoff)?;
        validate_non_zero_duration("TCP reconnect maximum backoff", self.max_backoff)?;
        if self.initial_backoff > self.max_backoff {
            return Err(Error::Config(
                "TCP reconnect initial backoff must not exceed maximum backoff".into(),
            ));
        }
        Ok(())
    }
}

/// TCP 客户端配置。
#[derive(Debug, Clone)]
#[must_use]
pub struct TcpConfig {
    endpoint: Endpoint,
    request_timeout: Duration,
    identity: Identity,
    credentials: Credentials,
    reconnect: ReconnectPolicy,
    serialized_publish: bool,
    heartbeat_interval: Duration,
    connect_timeout: Duration,
    control_timeout: Duration,
    max_event_size: Option<usize>,
}

impl TcpConfig {
    /// 为指定 `endpoint` 构建 TCP 配置。
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            request_timeout: DEFAULT_TCP_REQUEST_TIMEOUT,
            identity: Identity::default(),
            credentials: Credentials::default(),
            reconnect: ReconnectPolicy::default(),
            serialized_publish: false,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            connect_timeout: DEFAULT_TCP_CONNECT_TIMEOUT,
            control_timeout: DEFAULT_TCP_CONTROL_TIMEOUT,
            max_event_size: None,
        }
    }

    /// 设置单次请求/发布操作的超时时间。
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// 覆盖请求携带的客户端身份信息。
    pub fn with_identity(mut self, identity: Identity) -> Self {
        self.identity = identity;
        self
    }

    /// 设置鉴权凭据。
    pub fn with_credentials(mut self, credentials: Credentials) -> Self {
        self.credentials = credentials;
        self
    }

    /// 配置断线重连策略。
    pub fn with_reconnect(mut self, reconnect: ReconnectPolicy) -> Self {
        self.reconnect = reconnect;
        self
    }

    /// 控制单个生产者同一时刻是否只允许一条 `publish` 调用在等待 ACK（默认关闭）。
    /// 排队等待发送资格与发送后等待 ACK 共享同一个 `request_timeout`；发布操作永远不会自动重试。
    ///
    /// 在存在 ACK 关联缺陷的 Java Runtime 版本上，开启该选项有助于降低 ACK 错配概率；
    /// 但其他生产者实例、广播、同步请求，以及超时或被取消后服务端仍在处理中的调用，
    /// 在服务端仍可能并发重叠。
    pub fn with_serialized_publish(mut self, enabled: bool) -> Self {
        self.serialized_publish = enabled;
        self
    }

    /// 覆盖默认的 30 秒 TCP 心跳探测间隔。每条连接最多同时存在一个在途心跳探测；
    /// 若心跳被服务端拒绝或连续两次发生控制超时，就会触发配置的恢复策略。
    pub fn with_heartbeat_interval(mut self, heartbeat_interval: Duration) -> Self {
        self.heartbeat_interval = heartbeat_interval;
        self
    }

    /// 覆盖 TCP Socket 建连超时时间。
    pub fn with_connect_timeout(mut self, connect_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self
    }

    /// 覆盖 `HELLO`、`LISTEN`、订阅和心跳响应的超时时间；
    /// 心跳超时从探测帧写出之后开始计时。
    pub fn with_control_timeout(mut self, control_timeout: Duration) -> Self {
        self.control_timeout = control_timeout;
        self
    }

    /// 按服务端部署配置 `eventMesh.server.maxEventSize`（正数，单位为 UTF-16 码元）
    /// 在发送前校验出站消息与回复的内容长度。
    /// 默认打包的 Runtime 值为 `1000`，SDK 默认不设此校验，仅受单帧大小上限约束。
    /// 发送 JSON 数值时建议为不同序列化器的格式差异预留一定余量。
    pub fn with_max_event_size(mut self, limit: usize) -> Self {
        self.max_event_size = Some(limit);
        self
    }

    /// 返回配置的消息内容长度上限（UTF-16 码元），未启用时返回 `None`。
    pub const fn max_event_size(&self) -> Option<usize> {
        self.max_event_size
    }

    /// 返回配置的服务端节点地址。
    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// 返回实际生效的请求超时时间（包含协议默认值）。
    pub const fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// 返回客户端身份信息。
    pub const fn identity(&self) -> &Identity {
        &self.identity
    }

    /// 返回鉴权凭据。
    pub const fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// 返回断线重连策略。
    pub const fn reconnect(&self) -> &ReconnectPolicy {
        &self.reconnect
    }

    /// 返回单个生产者是否串行化执行 `publish` 调用。
    pub const fn serialized_publish(&self) -> bool {
        self.serialized_publish
    }

    /// 返回心跳探测间隔。
    pub const fn heartbeat_interval(&self) -> Duration {
        self.heartbeat_interval
    }

    /// 返回 TCP Socket 建连超时时间。
    pub const fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// 返回 TCP 协议控制指令的响应超时时间。
    pub const fn control_timeout(&self) -> Duration {
        self.control_timeout
    }

    #[cfg(feature = "tcp")]
    pub(crate) fn validate(&self) -> Result<()> {
        validate_non_zero_duration("request timeout", self.request_timeout)?;
        self.process_id()?;
        if self.max_event_size == Some(0) {
            return Err(Error::Config(
                "TCP max event size must be greater than zero".into(),
            ));
        }
        validate_non_zero_duration("TCP heartbeat interval", self.heartbeat_interval)?;
        validate_non_zero_duration("TCP connect timeout", self.connect_timeout)?;
        validate_non_zero_duration("TCP control timeout", self.control_timeout)?;
        self.reconnect.validate()
    }

    #[cfg(feature = "tcp")]
    pub(crate) fn process_id(&self) -> Result<i32> {
        self.identity.process_id().parse().map_err(|_| {
            Error::Config("TCP process ID must be a signed 32-bit decimal integer".into())
        })
    }
}

#[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
fn validate_non_zero_duration(name: &str, value: Duration) -> Result<()> {
    if value.is_zero() {
        return Err(Error::Config(format!("{name} must be greater than zero")));
    }
    Ok(())
}

#[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
pub(crate) fn validate_group(role: &str, group: &str) -> Result<()> {
    if group.trim().is_empty() {
        return Err(Error::Config(format!("{role} group must not be empty")));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
