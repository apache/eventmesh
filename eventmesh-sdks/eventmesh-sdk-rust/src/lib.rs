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

//! Apache EventMesh Rust SDK。
//!
//! # API 概览
//!
//! 使用前请先按需启用对应协议的 Feature，再创建传输层句柄：`GrpcChannel`（`grpc`）、
//! `HttpClient`（`http-client` 或 `http`）或 `TcpClient`（`tcp`）。其中 gRPC channel
//! 需要在其所属的 Tokio 运行时内完成连接，再显式传递给 gRPC 生产者或消费者角色。
//! 生产者可以直接接收 [`EventMeshMessage`]、[`Message`]，启用 `cloud_events` 后也支持
//! 直接传入 `cloudevents::Event`；消费者侧则统一投递 [`Message`]。节点地址、客户端身份、
//! 鉴权凭据、超时、HTTP TLS 及重连策略都在 [`config`] 中配置；消费订阅关系通过
//! [`Subscription`] 声明。
//!
//! [`Message`] 负责完整保留原生的 EventMesh 消息，以及（启用 `cloud_events` 时）
//! `cloudevents::Event`。它本身不是序列化格式：底层的 gRPC Protobuf、HTTP 表单
//! 和 TCP 帧编解码都属于各传输层的内部实现细节。
//!
//! # Feature 说明
//!
//! 默认不启用任何 Feature。按需开启 `grpc`、`http-client` 或 `tcp` 来引入对应传输层；
//! `http-server` 会额外提供由 SDK 托管的 axum 回调服务，而传统的 `http` Feature 同时包含
//! `http-client` 和 `http-server`。`cloud_events` 用于开启 CloudEvents 支持，`full` 则启用
//! 全部运行时 Feature。可运行的完整示例见仓库根目录的 README 和 `examples/`。
//!
//! # 投递与生命周期
//!
//! [`NotificationHandler`] 返回 `Result<()>`，[`RequestHandler`] 返回 `Result<Message>`，
//! 两者均支持直接传入异步闭包。混合模式的 gRPC 流接收单个返回 `Result<Option<Message>>` 的回调，
//! 由调用方按消息决定是否发送业务回复。HTTP Webhook 以及 TCP 生产者收到的未匹配成功响应仅支持
//! 单向通知语义。
//! 消费者和 TCP 生产者通过 `shutdown` 发出停止信号，通过 `join` 等待后台任务结束并获取错误。
//! 由 SDK 托管的 HTTP 消费者，以及 HTTP / gRPC 的 Webhook 注册句柄，还额外提供 `close`：
//! 它会等待在途心跳完成、停止后续调度、尝试向服务端注销订阅，并回收本地后台任务。
//! 状态未确认的 gRPC Webhook 注册则需要调用方显式移除。

#![deny(missing_docs, unsafe_code)]

mod common;
pub mod config;
mod error;
mod handler;
pub mod message;
mod model;
pub mod subscription;
pub mod webhook;

#[cfg(feature = "grpc")]
mod proto_gen;

#[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
mod transport;

/// gRPC 客户端 API。
#[cfg(feature = "grpc")]
pub mod grpc;

/// HTTP 客户端 API。
#[cfg(feature = "http-client")]
pub mod http;

/// TCP 客户端 API。
#[cfg(feature = "tcp")]
pub mod tcp;

#[cfg(feature = "tcp")]
pub use error::TcpReplayOperation;
pub use error::{combine_cleanup_results, Error, Result};
pub use handler::{NotificationHandler, RequestHandler};
pub use message::{DeliveryContext, EventMeshMessage, Message, MessageKind, PublishReceipt};
pub use subscription::{DeliveryMode, DeliveryType, Subscription};

#[cfg(feature = "grpc")]
pub use grpc::{GrpcChannel, GrpcProducer, GrpcStreamConsumer, GrpcWebhookConsumer};

#[cfg(feature = "http-client")]
pub use http::HttpClient;

#[cfg(feature = "tcp")]
pub use tcp::TcpClient;
