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

//! gRPC channel and role API.

use crate::config::GrpcConfig;
use crate::error::Result;
use crate::transport::grpc::ChannelClient;

pub use crate::transport::grpc::{GrpcProducer, GrpcStreamConsumer, GrpcWebhookConsumer};

/// A connected EventMesh gRPC channel.
///
/// Create the channel inside the Tokio runtime that will use it. Producers and
/// consumers built from clones of the channel share one multiplexed HTTP/2
/// connection. To use EventMesh from another runtime, connect another channel
/// in that runtime instead of moving this value across runtime lifetimes.
///
/// HTTP/2 flow control applies to the whole connection. Slow stream handlers
/// can stall responses to unrelated publish and heartbeat requests.
/// Call [`GrpcChannel::connect`] separately for producers and busy stream
/// consumers when they need independent progress.
///
/// A channel and its clones share a client identity. Only one stream may
/// own a given consumer group and topic on that channel, across all delivery
/// modes. Separate connections do not share this check. Use distinct client
/// identities (IP and PID) for peers consuming the same group and topic.
#[derive(Clone)]
pub struct GrpcChannel {
    config: GrpcConfig,
    inner: ChannelClient,
}

impl GrpcChannel {
    /// Validate `config` and open an independent connection on the current Tokio runtime.
    /// The ten-second connection timeout includes name resolution.
    pub async fn connect(config: GrpcConfig) -> Result<Self> {
        let inner = ChannelClient::connect(&config).await?;
        Ok(Self { config, inner })
    }

    pub(crate) fn into_parts(self) -> (ChannelClient, GrpcConfig) {
        (self.inner, self.config)
    }

    #[cfg(test)]
    pub(crate) fn connect_lazy(config: GrpcConfig) -> Result<Self> {
        let inner = ChannelClient::connect_lazy(&config)?;
        Ok(Self { config, inner })
    }
}
