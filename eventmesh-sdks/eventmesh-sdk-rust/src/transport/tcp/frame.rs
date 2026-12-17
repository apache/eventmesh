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

//! TCP wire-frame types: [`Command`], [`Header`], [`Package`], [`UserAgent`].
//!
//! These mirror `org.apache.eventmesh.common.protocol.tcp.*` on the Java side
//! and are the in-memory representation decoded/encoded by [`super::codec`].

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::subscription::Subscription as TopicSubscription;

// ---------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------

/// Java TCP command names, serialized as JSON strings by the Runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Command {
    /// Client sends heartbeat packet to server.
    HeartbeatRequest,
    /// Server responds to client heartbeat.
    HeartbeatResponse,
    /// Client sends handshake request.
    HelloRequest,
    /// Server responds to handshake.
    HelloResponse,
    /// Client notifies server of active disconnect.
    ClientGoodbyeRequest,
    /// Server replies to client's disconnect notification.
    ClientGoodbyeResponse,
    /// Server notifies client of active disconnect.
    ServerGoodbyeRequest,
    /// Client replies to server's disconnect notification.
    ServerGoodbyeResponse,
    /// Subscription request.
    SubscribeRequest,
    /// Server replies to subscription.
    SubscribeResponse,
    /// Unsubscribe request.
    UnsubscribeRequest,
    /// Server replies to unsubscribe.
    UnsubscribeResponse,
    /// Request to start topic listening.
    ListenRequest,
    /// Server replies to listen request.
    ListenResponse,
    /// Client sends RR request to server.
    RequestToServer,
    /// Server pushes RR request to client.
    RequestToClient,
    /// Client ACKs RR request.
    RequestToClientAck,
    /// Client sends RR reply to server.
    ResponseToServer,
    /// Server pushes RR reply to client.
    ResponseToClient,
    /// Client ACKs RR reply.
    ResponseToClientAck,
    /// Client sends asynchronous events.
    AsyncMessageToServer,
    /// Server ACKs asynchronous events.
    AsyncMessageToServerAck,
    /// Server pushes asynchronous events to client.
    AsyncMessageToClient,
    /// Client ACKs asynchronous events.
    AsyncMessageToClientAck,
    /// Client sends broadcast message.
    BroadcastMessageToServer,
    /// Server ACKs broadcast message.
    BroadcastMessageToServerAck,
    /// Server pushes broadcast message to client.
    BroadcastMessageToClient,
    /// Client ACKs broadcast message.
    BroadcastMessageToClientAck,
    /// Business log reporting.
    #[serde(rename = "SYS_LOG_TO_LOGSERVER")]
    SysLogToLogServer,
    /// RMB tracking log reporting.
    #[serde(rename = "TRACE_LOG_TO_LOGSERVER")]
    TraceLogToLogServer,
    /// Server pushes redirection instruction.
    RedirectToClient,
    /// Client sends registration request.
    RegisterRequest,
    /// Server sends registration result.
    RegisterResponse,
    /// Client sends de-registration request.
    UnregisterRequest,
    /// Server sends de-registration result.
    UnregisterResponse,
    /// Client sends recommendation request.
    RecommendRequest,
    /// Server sends recommendation result.
    RecommendResponse,
}

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

/// Frame header — JSON-serialized on the wire.
///
/// The `cmd` field is serialized/deserialized as the Java `Command` enum
/// constant name string (e.g. `"HELLO_RESPONSE"`) to match the Java server's
/// `Header` JSON (where `Command` is serialized by Jackson's default enum
/// handling).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Header {
    /// Command type (serialized as the Java enum constant name).
    pub cmd: Command,
    /// Status code (0 = success).
    pub code: i32,
    /// Optional description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    /// Opaque correlation key. Client requests use UUIDs, ACKs echo the original key.
    ///
    /// Optional on the wire: the Java runtime sends some server-initiated
    /// frames (`SERVER_GOODBYE_REQUEST`, `REDIRECT_TO_CLIENT`) with `seq =
    /// null`, which `JsonUtils` omits. Treating the field as `Option<String>`
    /// lets us decode those valid frames instead of rejecting them for a
    /// missing required field before `handle_inbound` can ACK them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<String>,
    /// Arbitrary key-value properties (e.g. `protocol_type`).
    #[serde(default)]
    pub properties: HashMap<String, serde_json::Value>,
}

impl Header {
    /// Client-originated requests always carry a correlation sequence.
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

    /// Set a string property.
    pub fn set_property(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.properties
            .insert(key.into(), serde_json::Value::String(value.into()));
        self
    }

    /// Get a string property.
    pub fn get_string_property(&self, key: &str) -> Option<&str> {
        self.properties.get(key).and_then(|v| v.as_str())
    }
}

// ---------------------------------------------------------------------------
// UserAgent
// ---------------------------------------------------------------------------

/// Client identity sent in the HELLO body (mirrors Java `UserAgent.java`).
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
    /// Build a `UserAgent` from the public identity configuration and the
    /// role's group, tagged with `purpose` ("pub" or "sub").
    ///
    /// `host` is the **client's** local IP (from the identity), NOT the server
    /// address. The Java runtime uses `session.getClient().getHost()` to stamp
    /// the `RSP_IP` CloudEvent extension on every pushed message, so a wrong
    /// value here corrupts tracing/metadata.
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
// Subscription body
// ---------------------------------------------------------------------------

/// Body for `SUBSCRIBE_REQUEST` / `UNSUBSCRIBE_REQUEST`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscription {
    /// Matches Java field name `topicList` (camelCase).
    #[serde(rename = "topicList")]
    pub topic_list: Vec<TopicSubscription>,
}

impl Subscription {
    pub fn new(topics: Vec<TopicSubscription>) -> Self {
        Self { topic_list: topics }
    }
}

/// Body for `REDIRECT_TO_CLIENT`.
///
/// Mirrors `org.apache.eventmesh.common.protocol.tcp.RedirectInfo`, whose
/// fields are `ip` (String) and `port` (int). The runtime emits this in
/// `EventMeshTcp2Client.redirectClient2NewEventMesh` to tell the client which
/// EventMesh node to reconnect to during a rebalance. The previous shape only
/// had a defaulted `redirect_to`, which serde silently discarded the target
/// address for, making any redirect handling impossible.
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

/// Type-erased body of a [`Package`].
///
/// On the wire, most bodies are JSON. The codec dispatches on the header's
/// `Command` to decide which Rust type to deserialize into (mirrors the Java
/// `Codec.deserializeBody` switch).
#[derive(Debug, Clone, Default)]
pub enum PackageBody {
    /// No body (heartbeat, goodbye, listen, ...).
    #[default]
    Empty,
    /// HELLO / RECOMMEND body.
    UserAgent(Box<UserAgent>),
    /// SUBSCRIBE / UNSUBSCRIBE body.
    Subscription(Subscription),
    /// REDIRECT_TO_CLIENT body.
    RedirectInfo(RedirectInfo),
    /// A raw JSON string — deferred to the protocol layer (most message /
    /// ACK commands). Mirrors the Java "return bodyJsonString" default.
    Text(String),
    /// Raw bytes — used for CloudEvents bodies (serialized by the caller).
    Bytes(Vec<u8>),
}

/// The wire envelope — a [`Header`] plus an optional [`PackageBody`].
///
/// Mirrors Java `Package.java`.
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
