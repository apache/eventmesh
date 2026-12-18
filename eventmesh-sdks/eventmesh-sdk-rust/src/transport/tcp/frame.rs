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

//! TCP 线协议帧类型：[`Command`]、[`Header`]、[`Package`]、[`UserAgent`]。
//!
//! 这些类型对应 Java 侧的 `org.apache.eventmesh.common.protocol.tcp.*`，
//! 也是 [`super::codec`] 编解码的内存表示。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::subscription::Subscription as TopicSubscription;

// ---------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------

/// Java TCP 协议命令名，Runtime 会按 JSON 字符串进行序列化。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Command {
    /// 客户端发往服务端的心跳包。
    HeartbeatRequest,
    /// 服务端对客户端心跳的响应。
    HeartbeatResponse,
    /// 客户端发起的握手请求。
    HelloRequest,
    /// 服务端对握手的响应。
    HelloResponse,
    /// 客户端通知服务端主动断开连接。
    ClientGoodbyeRequest,
    /// 服务端对客户端断连通知的响应。
    ClientGoodbyeResponse,
    /// 服务端通知客户端主动断开连接。
    ServerGoodbyeRequest,
    /// 客户端对服务端断连通知的响应。
    ServerGoodbyeResponse,
    /// 订阅请求。
    SubscribeRequest,
    /// 服务端对订阅请求的响应。
    SubscribeResponse,
    /// 取消订阅请求。
    UnsubscribeRequest,
    /// 服务端对取消订阅请求的响应。
    UnsubscribeResponse,
    /// 请求开始监听已订阅的 topic。
    ListenRequest,
    /// 服务端对监听请求的响应。
    ListenResponse,
    /// 客户端发往服务端的 Request/Reply 请求。
    RequestToServer,
    /// 服务端推送给客户端的 Request/Reply 请求。
    RequestToClient,
    /// 客户端对 Request/Reply 请求的 ACK。
    RequestToClientAck,
    /// 客户端发往服务端的 Request/Reply 回复。
    ResponseToServer,
    /// 服务端推送给客户端的 Request/Reply 回复。
    ResponseToClient,
    /// 客户端对 Request/Reply 回复的 ACK。
    ResponseToClientAck,
    /// 客户端发送异步事件。
    AsyncMessageToServer,
    /// 服务端对异步事件的 ACK。
    AsyncMessageToServerAck,
    /// 服务端推送给客户端的异步事件。
    AsyncMessageToClient,
    /// 客户端对异步事件的 ACK。
    AsyncMessageToClientAck,
    /// 客户端发送广播消息。
    BroadcastMessageToServer,
    /// 服务端对广播消息的 ACK。
    BroadcastMessageToServerAck,
    /// 服务端推送给客户端的广播消息。
    BroadcastMessageToClient,
    /// 客户端对广播消息的 ACK。
    BroadcastMessageToClientAck,
    /// 业务日志上报。
    #[serde(rename = "SYS_LOG_TO_LOGSERVER")]
    SysLogToLogServer,
    /// RMB 链路追踪日志上报。
    #[serde(rename = "TRACE_LOG_TO_LOGSERVER")]
    TraceLogToLogServer,
    /// 服务端下发的重定向指令。
    RedirectToClient,
    /// 客户端注册请求。
    RegisterRequest,
    /// 服务端注册结果响应。
    RegisterResponse,
    /// 客户端反注册请求。
    UnregisterRequest,
    /// 服务端反注册结果响应。
    UnregisterResponse,
    /// 客户端推荐节点请求。
    RecommendRequest,
    /// 服务端推荐节点结果响应。
    RecommendResponse,
}

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

/// 帧头——线上以 JSON 格式传输。
///
/// `cmd` 字段按 Java `Command` 枚举常量名字符串（如 `"HELLO_RESPONSE"`）编解码，
/// 以匹配 Java 服务端 Jackson 默认的枚举序列化结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    /// 命令类型（序列化为 Java 枚举常量名）。
    pub cmd: Command,
    /// 状态码（`0` 表示成功）。
    pub code: i32,
    /// 可选的错误或状态描述。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    /// 不透明的请求-响应关联键：客户端请求填入 UUID，ACK 原样回显。
    ///
    /// 线上该字段可省略：Java Runtime 发送部分服务端主动发起的帧（如
    /// `SERVER_GOODBYE_REQUEST`、`REDIRECT_TO_CLIENT`）时 `seq = null`，`JsonUtils`
    /// 会直接省掉这个字段。因此这里定义为 `Option<String>`，确保这些合法帧能正常解码并交给
    /// `handle_inbound` 响应，而不会因为缺字段在解码阶段直接报错。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<String>,
    /// 任意键值对扩展属性（例如 `protocoltype`）。
    #[serde(default)]
    pub properties: HashMap<String, serde_json::Value>,
}

impl Header {
    /// 客户端主动发起的请求总是带有请求关联序列号。
    pub fn new(cmd: Command, seq: impl Into<String>) -> Self {
        Self::with_optional_seq(cmd, Some(seq.into()))
    }

    pub(super) fn with_optional_seq(cmd: Command, seq: Option<String>) -> Self {
        Self {
            cmd,
            code: 0,
            desc: None,
            seq,
            properties: HashMap::new(),
        }
    }

    /// 设置字符串类型的扩展属性。
    pub fn set_property(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.properties
            .insert(key.into(), serde_json::Value::String(value.into()));
        self
    }

    /// 获取字符串类型的扩展属性。
    pub fn get_string_property(&self, key: &str) -> Option<&str> {
        self.properties.get(key).and_then(|v| v.as_str())
    }
}

// ---------------------------------------------------------------------------
// UserAgent
// ---------------------------------------------------------------------------

/// 在 `HELLO` 帧体中上报的客户端身份信息（对应 Java 的 `UserAgent.java`）。
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct UserAgent {
    #[serde(default)]
    pub env: String,
    #[serde(default)]
    pub subsystem: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub pid: i32,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: i32,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub idc: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub purpose: String,
    #[serde(default)]
    pub unack: i32,
}

impl UserAgent {
    /// 根据客户端身份配置、角色所属 group 以及用途标识 `purpose`（`"pub"` 或 `"sub"`）
    /// 构造 `UserAgent`。
    ///
    /// 注意：`host` 填的是**客户端本机 IP**（来自身份配置），而不是服务端地址。
    /// Java Runtime 会读取 `session.getClient().getHost()` 来填充每条推送消息的
    /// `RSP_IP` CloudEvent 扩展字段，如果填错会污染链路追踪和路由元数据。
    pub fn from_role(
        config: &crate::config::TcpConfig,
        group: impl Into<String>,
        purpose: &str,
    ) -> crate::Result<Self> {
        let identity = config.identity();
        let credentials = config.credentials();
        Ok(Self {
            env: identity.env().to_string(),
            subsystem: identity.system().to_string(),
            path: String::new(),
            pid: config.process_id()?,
            host: identity.ip().to_string(),
            port: i32::from(config.endpoint().port()),
            version: "1.0".to_string(),
            username: credentials.username().to_string(),
            password: credentials.password().to_string(),
            token: credentials.token().unwrap_or_default().to_string(),
            idc: identity.idc().to_string(),
            group: group.into(),
            purpose: purpose.to_string(),
            unack: 0,
        })
    }
}

impl std::fmt::Debug for UserAgent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserAgent")
            .field("env", &self.env)
            .field("subsystem", &self.subsystem)
            .field("path", &self.path)
            .field("pid", &self.pid)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("version", &self.version)
            .field("username", &self.username)
            .field("password", &"***")
            .field("token", &"***")
            .field("idc", &self.idc)
            .field("group", &self.group)
            .field("purpose", &self.purpose)
            .field("unack", &self.unack)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// 订阅请求体
// ---------------------------------------------------------------------------

/// `SUBSCRIBE_REQUEST` / `UNSUBSCRIBE_REQUEST` 的帧体。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    /// 对应 Java 侧的小驼峰字段名 `topicList`。
    #[serde(rename = "topicList")]
    pub topic_list: Vec<TopicSubscription>,
}

impl Subscription {
    pub fn new(topics: Vec<TopicSubscription>) -> Self {
        Self { topic_list: topics }
    }
}

/// `REDIRECT_TO_CLIENT` 的帧体。
///
/// 对应 `org.apache.eventmesh.common.protocol.tcp.RedirectInfo`，包含 `ip`（String）
/// 与 `port`（int）两个字段。Runtime 在负载均衡重分配期间会通过
/// `EventMeshTcp2Client.redirectClient2NewEventMesh` 下发该结构，告知客户端应重连到
/// 哪台新的 EventMesh 节点。早期的定义只放了一个带默认值的 `redirect_to` 字段，导致 serde
/// 静默丢弃了真正的目标地址，根本无法处理重定向。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedirectInfo {
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub port: u16,
}

// ---------------------------------------------------------------------------
// Package
// ---------------------------------------------------------------------------

/// [`Package`] 的类型擦除帧体枚举。
///
/// 线上绝大多数帧体都是 JSON。编解码器会根据 header 中的 `Command` 决定反序列化成哪个
/// Rust 类型（对应 Java 的 `Codec.deserializeBody` 分支逻辑）。
#[derive(Debug, Clone, Default)]
pub enum PackageBody {
    /// 空帧体（心跳、`GOODBYE`、`LISTEN` 等）。
    #[default]
    Empty,
    /// `HELLO` / `RECOMMEND` 帧体。
    UserAgent(Box<UserAgent>),
    /// `SUBSCRIBE` / `UNSUBSCRIBE` 帧体。
    Subscription(Subscription),
    /// `REDIRECT_TO_CLIENT` 帧体。
    RedirectInfo(RedirectInfo),
    /// 原始 JSON 字符串，留给上层协议解析（绝大多数业务消息与 ACK 命令），
    /// 对应 Java 默认分支的 `return bodyJsonString`。
    Text(String),
    /// 原始字节数组，供调用方自行序列化的 CloudEvents 帧体使用。
    Bytes(Vec<u8>),
}

/// TCP 线协议信封——由一个 [`Header`] 和可选的 [`PackageBody`] 组成。
///
/// 对应 Java 的 `Package.java`。
#[derive(Debug, Clone)]
pub struct Package {
    pub header: Header,
    pub body: PackageBody,
}

impl Package {
    pub fn new(header: Header) -> Self {
        Self {
            header,
            body: PackageBody::Empty,
        }
    }

    pub fn with_body(mut self, body: PackageBody) -> Self {
        self.body = body;
        self
    }
}

#[cfg(test)]
mod tests;
