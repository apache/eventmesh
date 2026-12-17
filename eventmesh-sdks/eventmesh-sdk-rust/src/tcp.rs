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

//! Native TCP client API.
//!
//! TCP delivery ACKs carry the ACK command and the incoming frame's exact
//! sequence. The Java SDK 1.12 echoes the payload, while Rust sends an empty
//! body and no delivery properties. Runtime correlates ACKs by session and
//! sequence. A request handler's business reply travels in a separate frame.

use crate::config::TcpConfig;
use crate::error::Result;
use crate::handler::{Handlers, NoHandler};
use crate::{NotificationHandler, RequestHandler};

pub use crate::transport::tcp::{TcpConsumer, TcpProducer};

/// A configured EventMesh TCP client.
///
/// Each role requires a nonblank group name. An empty or whitespace-only
/// group returns [`crate::Error::Config`] before the connection opens.
///
/// A redirect during HELLO or the consumer's initial LISTEN returns
/// [`crate::Error::TcpRedirect`] from the role factory. Later redirects end
/// the session and surface through the role's `join()`. The SDK does not
/// follow the advertised target.
#[derive(Clone)]
pub struct TcpClient {
    config: TcpConfig,
}

impl TcpClient {
    /// Validate a TCP client configuration. Role factories open connections.
    pub fn new(config: TcpConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Connect a producer role to the TCP endpoint.
    pub async fn producer(&self, group: impl Into<String>) -> Result<TcpProducer> {
        TcpProducer::connect(self.config.clone(), group, None::<NoHandler>).await
    }

    /// Connect a producer that handles unmatched server response pushes.
    ///
    /// Normal request/reply responses remain owned by their originating futures.
    /// This corresponds to Java TCP's `registerPubBusiHandler`.
    pub async fn producer_with_handler(
        &self,
        group: impl Into<String>,
        notifications: impl NotificationHandler,
    ) -> Result<TcpProducer> {
        TcpProducer::connect(self.config.clone(), group, Some(notifications)).await
    }

    /// Connect a consumer for asynchronous deliveries and broadcasts.
    pub async fn consumer(
        &self,
        group: impl Into<String>,
        notifications: impl NotificationHandler,
    ) -> Result<TcpConsumer> {
        TcpConsumer::connect(
            self.config.clone(),
            group,
            Handlers::notifications(notifications),
        )
        .await
    }

    /// Connect a consumer for [`crate::DeliveryType::Sync`] subscriptions.
    /// A successful handler must return a reply, which is sent before the ACK.
    /// A reply that cannot be encoded stops the consumer without sending either
    /// frame. [`TcpConsumer::join`] returns the original error, including
    /// [`crate::Error::InvalidMessage`] for an empty native reply and
    /// [`crate::Error::InvalidArgument`] for a reply exceeding
    /// [`TcpConfig::with_max_event_size`] or the 4 MiB frame limit.
    pub async fn request_consumer(
        &self,
        group: impl Into<String>,
        requests: impl RequestHandler,
    ) -> Result<TcpConsumer> {
        TcpConsumer::connect(self.config.clone(), group, Handlers::requests(requests)).await
    }

    /// Connect a consumer for both notifications and synchronous requests.
    ///
    /// The incoming TCP command selects the handler. Only `REQUEST_TO_CLIENT`
    /// calls the request handler, even if other consumers in the group
    /// registered the topic with different settings. The same reply limit
    /// and failure behavior as [`Self::request_consumer`] apply.
    pub async fn consumer_with_requests(
        &self,
        group: impl Into<String>,
        notifications: impl NotificationHandler,
        requests: impl RequestHandler,
    ) -> Result<TcpConsumer> {
        TcpConsumer::connect(
            self.config.clone(),
            group,
            Handlers::both(notifications, requests),
        )
        .await
    }
}

#[cfg(test)]
mod tests;
