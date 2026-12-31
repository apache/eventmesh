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

//! EventMesh 服务端返回的状态码与请求码定义。

/// EventMesh 服务端在 gRPC CloudEvent `statuscode` 属性中返回的状态码
/// （对应 Java 端 `org.apache.eventmesh.common.protocol.grpc.common.StatusCode`）。
///
/// 心跳返回状态码 `30` 表示服务端要求客户端重新上报订阅。
#[cfg(feature = "grpc")]
pub struct StatusCode;
#[cfg(feature = "grpc")]
impl StatusCode {
    pub const PROTOCOL_HEADER_ERR: i32 = 6;
    pub const PROTOCOL_BODY_ERR: i32 = 7;
    pub const SUBSCRIBE_ERR: i32 = 17;
    pub const ACL_ERR: i32 = 20;
    pub const CLIENT_RESUBSCRIBE: i32 = 30;
}

/// HTTP 注册与心跳处理中用到的 Runtime `retCode` 返回码
/// （对应 Java 端 `org.apache.eventmesh.common.protocol.http.common.EventMeshRetCode`）。
#[cfg(feature = "http-client")]
pub(crate) struct HttpRetCode;
#[cfg(feature = "http-client")]
impl HttpRetCode {
    pub const OVERLOAD: i32 = 1;
    pub const INVALID_REQUEST_CODE: i32 = 2;
    pub const PROTOCOL_HEADER_ERR: i32 = 6;
    pub const PROTOCOL_BODY_ERR: i32 = 7;
    pub const STOP: i32 = 9;
    pub const PROCESSOR_REJECTED: i32 = 10;
    pub const RUNTIME_ERR: i32 = 18;
    pub const HEARTBEAT_ERR: i32 = 21;
    pub const ACL_ERR: i32 = 22;
    pub const SEND_OVER_LIMIT: i32 = 23;
}

/// HTTP 消费者返回给服务端的消费结果码（以 `{"retCode": n}` 形式写入 Webhook 响应体），
/// 对应 Java 端的 `ClientRetCode`。
#[cfg(feature = "http-client")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientRetCode {
    /// 消费成功。
    Ok = 1,
    /// 临时处理失败，通知 Broker/Runtime 稍后重试投递。
    Retry = 2,
}

/// HTTP 根路径路由使用的 `code` 请求头命令码。
#[cfg(feature = "http-client")]
pub struct RequestCode;
#[cfg(feature = "http-client")]
impl RequestCode {
    pub const MSG_SEND_ASYNC: i32 = 104;
    pub const HEARTBEAT: i32 = 203;
    pub const SUBSCRIBE: i32 = 206;
    pub const UNSUBSCRIBE: i32 = 207;
}
