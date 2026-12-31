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

//! 内部消息、订阅及服务端响应模型。

pub(crate) mod delivery;
pub mod message;
#[cfg(any(test, feature = "grpc", feature = "http-client", feature = "tcp"))]
pub mod response;
#[cfg(any(feature = "grpc", feature = "http-client"))]
pub mod subscription;

pub use delivery::DeliveryContext;
pub use message::EventMeshMessage;
#[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
pub use response::PublishResponse;
#[cfg(any(feature = "grpc", feature = "http-client"))]
pub use subscription::HeartbeatItem;

/// SDK 向服务端通告的线级协议类型（对应 `protocoltype` 属性）。
#[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventMeshProtocolType {
    /// 原生 CloudEvents 协议（`io.cloudevents`）。
    CloudEvents,
    /// SDK 轻量级原生消息模型 `EventMeshMessage`。
    EventMeshMessage,
}

#[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
impl EventMeshProtocolType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CloudEvents => "cloudevents",
            Self::EventMeshMessage => "eventmeshmessage",
        }
    }
}
