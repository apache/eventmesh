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

//! gRPC transport for the EventMesh server.
//!
//! - [`GrpcProducer`] implements publishing, batch publishing, and request/reply.
//! - [`GrpcStreamConsumer`] opens a bidirectional stream and dispatches
//!   delivered messages to a [`crate::NotificationHandler`] or [`crate::RequestHandler`].
//! - [`GrpcWebhookConsumer`] is a lightweight RPC-only client for webhook
//!   subscriptions.
//!
//! Wire format is CloudEvents-protobuf; [`crate::EventMeshMessage`] is converted at
//! the boundary by [`codec`].

pub(crate) mod client;
pub(crate) mod codec;
pub(crate) mod consumer;
mod heartbeat;
mod producer;

pub(crate) use client::ChannelClient;
pub use consumer::{GrpcStreamConsumer, GrpcWebhookConsumer};
pub use producer::GrpcProducer;

mod subscription;

#[cfg(test)]
mod tests;
