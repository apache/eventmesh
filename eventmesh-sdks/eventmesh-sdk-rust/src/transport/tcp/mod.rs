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

//! EventMesh Rust SDK 的原生 TCP 传输层实现。
//!
//! TCP 传输层使用 EventMesh 二进制线协议（带 `"EventMesh"` 魔数前缀的长度前缀帧）
//! 与 Java Runtime 的 TCP 端点通信（默认端口 `10000`）。
//!
//! Producer 提供发布（publish）、Request/Reply 和广播（broadcast）操作；
//! Consumer 将服务端推送解码为 [`crate::Message`]，并按收到的命令分发给
//! [`crate::NotificationHandler`] 或 [`crate::RequestHandler`]。公开的客户端 API 见 [`crate::tcp`]。
//!
//! # 通过 TCP 使用 CloudEvents
//!
//! 开启 `cloud_events` feature 后，TCP Producer 可通过 [`crate::Message`] 直接发送原生
//! [`cloudevents::Event`]，Consumer 也会把收到的 CloudEvents 原样保留为 `Message::CloudEvent`。
//!
//! `datacontenttype` 必须设为 `application/cloudevents+json`——这是 Java Runtime
//! 在 TCP CloudEvents 路径下唯一注册的序列化器。文本和字节负载都必须是合法 JSON，
//! 可直接用 `serde_json::json!` 传入结构化数据或 JSON 字符串。
//!
//! ```
//! # #[cfg(feature = "cloud_events")]
//! # {
//! use cloudevents::{EventBuilder, EventBuilderV10};
//!
//! let event = EventBuilderV10::new()
//!     .id("1")
//!     .source("https://example.com")
//!     .ty("com.example.event")
//!     .subject("orders")
//!     .data("application/cloudevents+json", serde_json::json!({"msg": "hi"}))
//!     .build()?;
//! # let _: eventmesh::Message = event.into();
//! # }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub mod codec;
pub mod connection;
pub mod consumer;
pub(crate) mod delivery;
pub mod frame;
pub mod message;
pub mod producer;

pub use consumer::TcpConsumer;
pub use producer::TcpProducer;
