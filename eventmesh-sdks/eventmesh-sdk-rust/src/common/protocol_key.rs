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

//! 跨协议通用的 CloudEvent 属性键名常量。
//!
//! 与服务端的 `org.apache.eventmesh.common.protocol.grpc.common.ProtocolKey` 一一对应。
//! 所有属性键均为小写字符串：在 gRPC 中存放在 CloudEvent 的 `attributes` map 中，
//! 在 HTTP / TCP 中则作为请求头或协议头字段传输。

/// 集中存放 EventMesh 协议约定的标准属性键名常量。
pub struct ProtocolKey;
impl ProtocolKey {
    pub const PROTOCOL_TYPE: &str = "protocoltype";
    pub const PROTOCOL_VERSION: &str = "protocolversion";
    pub const PROTOCOL_DESC: &str = "protocoldesc";
    pub const TTL: &str = "ttl";
    #[cfg(any(
        feature = "grpc",
        all(feature = "http-client", feature = "cloud_events")
    ))]
    pub const PROTOCOL_DESC_GRPC_CLOUD_EVENT: &str = "grpc-cloud-event";
}

#[cfg(feature = "grpc")]
impl ProtocolKey {
    // ---- 客户端身份字段（每次请求均需携带）----
    pub const ENV: &str = "env";
    pub const IDC: &str = "idc";
    pub const SYS: &str = "sys";
    pub const PID: &str = "pid";
    pub const IP: &str = "ip";
    pub const USERNAME: &str = "username";
    pub const PASSWD: &str = "passwd";
    pub const LANGUAGE: &str = "language";

    // ---- 消息路由字段 ----
    pub const SEQ_NUM: &str = "seqnum";
    pub const UNIQUE_ID: &str = "uniqueid";
    pub const PRODUCERGROUP: &str = "producergroup";
    pub const CONSUMERGROUP: &str = "consumergroup";
    pub const URL: &str = "url";
    pub const CLIENT_TYPE: &str = "clienttype";
    pub const SUB_MESSAGE_TYPE: &str = "submessagetype";

    // ---- CloudEvents 标准规范属性（在 attributes map 中统一转为小写）----
    pub const DATA_CONTENT_TYPE: &str = "datacontenttype";
    #[cfg(feature = "cloud_events")]
    pub const DATA_SCHEMA: &str = "dataschema";
    #[cfg(feature = "cloud_events")]
    pub const SCHEMA_URL: &str = "schemaurl";
    pub const SUBJECT: &str = "subject";
    #[cfg(feature = "cloud_events")]
    pub const TIME: &str = "time";

    // ---- 服务端 -> 客户端响应字段（gRPC）----
    pub const GRPC_RESPONSE_CODE: &str = "statuscode";
    pub const GRPC_RESPONSE_MESSAGE: &str = "responsemessage";
    pub const GRPC_RESPONSE_TIME: &str = "time";

    // ---- 订阅回复标记 ----
    pub const SUBSCRIPTION_REPLY: &str = "subscription_reply";
}
