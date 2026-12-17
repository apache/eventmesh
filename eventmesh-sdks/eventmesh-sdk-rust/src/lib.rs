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

//! Apache EventMesh Rust SDK.
//!
//! # API map
//!
//! Start with a feature-gated transport handle: `GrpcChannel` (`grpc`),
//! `HttpClient` (`http-client` or `http`), or `TcpClient` (`tcp`). A gRPC channel is
//! connected inside its owning Tokio runtime and passed explicitly to gRPC
//! producer and consumer roles. Producers accept [`EventMeshMessage`], [`Message`]
//! and, with `cloud_events`, `cloudevents::Event` directly. Consumers always
//! deliver a [`Message`]. Use [`config`] for endpoints, identity,
//! credentials, timeouts, HTTP TLS, and reconnect settings; use
//! [`Subscription`] to declare what a consumer receives.
//!
//! `Message` preserves native EventMesh messages and, with `cloud_events`,
//! `cloudevents::Event`. It is not a serialization format: gRPC protobuf,
//! HTTP form, and TCP frame encoding remain transport implementation details.
//!
//! # Features
//!
//! The default feature set is empty. Enable `grpc`, `http-client`, or `tcp` for a
//! transport; `http-server` adds the managed axum callback server. The original
//! `http` feature includes both HTTP features. `cloud_events` adds CloudEvents support. `full` enables every
//! runtime feature. See the repository README and
//! `examples/` for runnable programs.
//!
//! # Delivery and lifecycle
//!
//! [`NotificationHandler`] returns `Result<()>`. [`RequestHandler`] returns
//! `Result<Message>`. Both accept asynchronous closures. A mixed gRPC stream
//! takes one callback returning `Result<Option<Message>>` to decide which
//! deliveries receive a business reply. HTTP webhooks and
//! unmatched TCP producer responses support notifications only.
//! Consumers and TCP producers use `shutdown` to signal cancellation.
//! `join` waits for background work and reports failures. Managed HTTP consumers
//! and both HTTP and gRPC webhook registrations additionally expose `close` to
//! drain in-flight heartbeats, stop further scheduling, attempt remote cleanup,
//! and join local work.
//! Unconfirmed gRPC webhook registrations require explicit removal.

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

/// gRPC client API.
#[cfg(feature = "grpc")]
pub mod grpc;

/// HTTP client API.
#[cfg(feature = "http-client")]
pub mod http;

/// TCP client API.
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
