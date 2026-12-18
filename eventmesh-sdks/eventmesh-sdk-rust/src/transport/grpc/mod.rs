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

//! 对接 EventMesh 服务端的 gRPC 传输层实现。
//!
//! - [`GrpcProducer`] 负责单条发布、批量发布以及 Request/Reply。
//! - [`GrpcStreamConsumer`] 建立双向流，把推送过来的消息分发给
//!   [`crate::NotificationHandler`] 或 [`crate::RequestHandler`]。
//! - [`GrpcWebhookConsumer`] 是轻量的纯 RPC 客户端，仅用于管理 Webhook 订阅。
//!
//! 底层协议采用 CloudEvents-Protobuf；[`crate::EventMeshMessage`] 在边界处由
//! [`codec`] 完成转换。

mod client;
pub(crate) mod codec;
pub(crate) mod consumer;
mod heartbeat;
mod producer;

pub use client::GrpcChannel;
pub use consumer::{GrpcStreamConsumer, GrpcWebhookConsumer};
pub use producer::GrpcProducer;

mod subscription;

#[cfg(test)]
mod tests;
