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

//! Native TCP transport for the EventMesh Rust SDK.
//!
//! The TCP transport uses the EventMesh binary wire protocol (length-prefixed
//! frames with a `"EventMesh"` magic prefix) to communicate with the Java
//! runtime's TCP endpoint (default port `10000`).
//!
//! Producers provide publishing, request/reply, and broadcast operations.
//! Consumers decode deliveries into [`crate::Message`] and dispatch them to
//! [`crate::NotificationHandler`] or [`crate::RequestHandler`] according to
//! the incoming command. See [`crate::tcp`] for the public client API.
//!
//! # CloudEvents over TCP
//!
//! With the `cloud_events` feature, the TCP producer accepts native
//! [`cloudevents::Event`] values through [`crate::Message`]. Consumers preserve inbound
//! CloudEvents as `Message::CloudEvent` values.
//!
//! Set `datacontenttype` to `application/cloudevents+json`. This is the only
//! serializer registered for TCP CloudEvents in the Java Runtime. Text
//! and byte payloads must be valid JSON. Use `serde_json::json!` to pass
//! structured data or a JSON string directly.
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
