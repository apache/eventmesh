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

//! EventMesh 的 HTTP 传输层实现。
//!
//! 提供基于 HTTP 的生产者 [`HttpProducer`]、用于注册 Webhook 订阅的
//! [`WebhookRegistration`]，以及内置的 [`WebhookServer`]，用于接收来自
//! EventMesh Runtime 推送的消息。
//!
//! # 线格式（Wire format）
//!
//! 所有请求体均采用 `application/x-www-form-urlencoded` 编码，业务 JSON 负载放在
//! `content` 字段中，与 Java SDK 保持一致。Runtime 向消费者注册的 Webhook URL 推送
//! 消息时也使用相同格式，并期望收到 `{"retCode": <int>}` 格式的 JSON 响应。
//!
//! # 接收推送消息
//!
//! 协议层的 HTTP 消费者负责向 Runtime 注册 Webhook URL 并维持心跳。对外暴露的高层封装
//! 通常会将其与一个已绑定端口的后台 axum 服务组合使用；如果应用希望自行托管回调端点，
//! 也可以直接使用注册 API 和底层的编解码工具：
//!
//! 1. **内置服务端** — [`WebhookServer`] 支持在注册 URL 之前先完成端口绑定，从而避免
//!    回调尚未就绪就收到推送的启动竞态问题。
//! 2. **自建端点** — 可以使用任意 HTTP 框架（axum、actix、原生 hyper 等）托管服务，
//!    并借助框架无关的 [`codec`](crate::transport::http::codec) 工具
//!    （[`codec::parse_push_body`]、[`codec::PushMessageRequestBody::to_message`]、
//!    [`codec::WebhookReply`]）完成解码与应答。完整示例见 `http_consumer_custom`。

pub mod client;
pub mod codec;
pub mod consumer;
pub mod producer;
#[cfg(feature = "http-server")]
pub mod server;
#[cfg(feature = "http-server")]
mod webhook;

pub use client::HttpClient;
pub use consumer::WebhookRegistration;
pub use producer::HttpProducer;
#[cfg(feature = "http-server")]
pub use server::WebhookServer;
