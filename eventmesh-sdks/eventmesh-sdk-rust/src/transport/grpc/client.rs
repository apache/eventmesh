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

//! Low-level gRPC client backed by a connected tonic [`Channel`].

use std::sync::Arc;
use std::time::Duration;

use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Streaming};

use super::subscription::StreamRegistry;
use crate::config::GrpcConfig;
use crate::error::{Error, Result};
use crate::proto_gen::{
    ConsumerServiceClient, HeartbeatServiceClient, PbCloudEvent, PbCloudEventBatch,
    PublisherServiceClient,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

// grpc-timeout has at most eight digits and hours are its largest unit.
// tonic panics in Request::set_timeout when no such representation exists.
fn validate_deadline(timeout: Duration) -> std::result::Result<(), String> {
    if timeout.as_secs() / 3600 > 99_999_999 {
        return Err("gRPC request timeout must be less than 100000000 hours".into());
    }
    Ok(())
}

fn unary_request<T>(payload: T, timeout: Duration) -> Result<Request<T>> {
    validate_deadline(timeout).map_err(Error::InvalidArgument)?;
    let mut request = Request::new(payload);
    request.set_timeout(timeout);
    Ok(request)
}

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
    pub(super) config: Arc<GrpcConfig>,
    channel: Channel,
    pub(super) streams: StreamRegistry,
}

impl GrpcChannel {
    fn new(config: GrpcConfig, channel: Channel) -> Self {
        Self {
            config: Arc::new(config),
            channel,
            streams: StreamRegistry::default(),
        }
    }

    /// Validate `config` and open an independent connection on the current Tokio runtime.
    /// The ten-second connection timeout includes name resolution.
    pub async fn connect(config: GrpcConfig) -> Result<Self> {
        config.validate()?;
        let channel = Self::finish_connect(Self::endpoint(&config)?.connect()).await?;
        Ok(Self::new(config, channel))
    }

    async fn finish_connect(
        connect: impl std::future::Future<
            Output = std::result::Result<Channel, tonic::transport::Error>,
        >,
    ) -> Result<Channel> {
        // The connector's socket timeout alone does not bound DNS resolution.
        tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| Error::Timeout(CONNECT_TIMEOUT))?
            .map_err(Error::from)
    }

    fn endpoint(config: &GrpcConfig) -> Result<Endpoint> {
        validate_deadline(config.request_timeout()).map_err(Error::Config)?;
        let uri = format!("http://{}", config.endpoint().authority());
        let endpoint = Endpoint::from_shared(uri.clone())
            .map_err(|e| Error::Config(format!("bad endpoint {uri:?}: {e}")))?
            .connect_timeout(CONNECT_TIMEOUT)
            // No channel-wide request timeout: it would wrongly cap the
            // long-lived subscribe_stream RPC. Publish, batch, and
            // request_reply calls apply per-request gRPC deadlines instead
            // (see `finish_unary`).
            .keep_alive_while_idle(true)
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(100)));
        Ok(endpoint)
    }

    #[cfg(test)]
    pub(crate) fn connect_lazy(config: GrpcConfig) -> Result<Self> {
        config.validate()?;
        let channel = Self::endpoint(&config)?.connect_lazy();
        Ok(Self::new(config, channel))
    }

    fn publisher_client(&self) -> PublisherServiceClient<Channel> {
        PublisherServiceClient::new(self.channel.clone())
            .max_decoding_message_size(self.config.max_decoding_message_size())
    }

    fn consumer_client(&self) -> ConsumerServiceClient<Channel> {
        ConsumerServiceClient::new(self.channel.clone())
            .max_decoding_message_size(self.config.max_decoding_message_size())
    }

    /// Publish one event with a gRPC deadline and a local timeout.
    pub(super) async fn publish(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        let timeout = self.config.request_timeout();
        let request = unary_request(event, timeout)?;
        Self::finish_unary(self.publisher_client().publish(request), timeout).await
    }

    /// Publish a batch of events with the same per-request gRPC deadline as
    /// [`GrpcChannel::publish`].
    pub(super) async fn batch_publish(&self, events: PbCloudEventBatch) -> Result<PbCloudEvent> {
        let timeout = self.config.request_timeout();
        let request = unary_request(events, timeout)?;
        Self::finish_unary(self.publisher_client().batch_publish(request), timeout).await
    }

    /// Send a request and await the reply. `timeout` is applied as a gRPC
    /// deadline so the server can observe it; expiry surfaces as
    /// [`Error::Timeout`].
    pub(super) async fn request_reply(
        &self,
        event: PbCloudEvent,
        timeout: Duration,
    ) -> Result<PbCloudEvent> {
        let request = unary_request(event, timeout)?;
        Self::finish_unary(self.publisher_client().request_reply(request), timeout).await
    }

    /// Await a unary RPC and translate deadline expirations into
    /// [`Error::Timeout`].
    ///
    /// A server can report DEADLINE_EXCEEDED. Tonic's local timeout layer
    /// instead wraps a typed timeout in CANCELLED. Peer text is arbitrary.
    async fn finish_unary<T, F>(call: F, timeout: Duration) -> Result<T>
    where
        F: std::future::Future<Output = std::result::Result<tonic::Response<T>, tonic::Status>>,
    {
        // tonic's channel timeout ends at the HTTP/2 response headers.
        // Also bound readiness, response body and trailers locally.
        match tokio::time::timeout(timeout, call)
            .await
            .map_err(|_| Error::Timeout(timeout))?
        {
            Ok(response) => Ok(response.into_inner()),
            Err(status) if Self::is_deadline_expiration(&status) => Err(Error::Timeout(timeout)),
            Err(status) => Err(Error::from(status)),
        }
    }

    fn is_deadline_expiration(status: &tonic::Status) -> bool {
        match status.code() {
            tonic::Code::DeadlineExceeded => true,
            tonic::Code::Cancelled => {
                let source = std::error::Error::source(status);
                std::iter::successors(source, |error| error.source())
                    .any(|error| error.is::<tonic::TimeoutExpired>())
            }
            _ => false,
        }
    }

    /// Subscribe via webhook (server POSTs events to the URL). Returns the
    /// broker's ack CloudEvent.
    pub(super) async fn subscribe_webhook(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        Ok(self.consumer_client().subscribe(event).await?.into_inner())
    }

    /// Open a bidirectional stream subscription. The first message on the
    /// request stream should be the subscription CloudEvent.
    ///
    /// Wait at most 15 seconds for the server's response headers. This
    /// establishment timeout does not limit the lifetime of an open stream.
    /// Both current-thread and multi-thread Tokio runtimes can drive the
    /// connection while this future is awaited.
    pub(super) async fn subscribe_stream(
        &self,
        first: PbCloudEvent,
    ) -> Result<(
        tokio::sync::mpsc::Sender<PbCloudEvent>,
        Streaming<PbCloudEvent>,
    )> {
        let (tx, rx) = tokio::sync::mpsc::channel::<PbCloudEvent>(32);
        tx.send(first)
            .await
            .map_err(|e| Error::ChannelClosed(format!("stream open send: {e}")))?;
        let mut stream_client = self.consumer_client();

        // Bound the wait for response headers without setting a deadline on
        // the long-lived subscription stream.
        const STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
        let response = tokio::time::timeout(
            STREAM_OPEN_TIMEOUT,
            stream_client.subscribe_stream(Request::new(ReceiverStream::new(rx))),
        )
        .await
        .map_err(|_| Error::Timeout(STREAM_OPEN_TIMEOUT))??;
        Ok((tx, response.into_inner()))
    }

    pub(super) async fn unsubscribe(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        Ok(self
            .consumer_client()
            .unsubscribe(event)
            .await?
            .into_inner())
    }

    pub(super) async fn heartbeat(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        Ok(HeartbeatServiceClient::new(self.channel.clone())
            .max_decoding_message_size(self.config.max_decoding_message_size())
            .heartbeat(Request::new(event))
            .await?
            .into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Endpoint as EventMeshEndpoint, GrpcConfig};
    use crate::Error;

    #[test]
    fn plain_http_endpoint_builds_without_a_tokio_runtime() {
        let config = GrpcConfig::new(EventMeshEndpoint::new("127.0.0.1", 10_205).unwrap());
        let _ = GrpcChannel::endpoint(&config).unwrap();
    }

    #[test]
    fn ipv6_endpoint_builds_from_the_new_config() {
        let config = GrpcConfig::new(EventMeshEndpoint::new("::1", 10_205).unwrap());
        let _ = GrpcChannel::endpoint(&config).unwrap();
    }

    #[tokio::test]
    async fn unary_deadline_exceeded_is_reported_as_timeout() {
        let timeout = Duration::from_millis(25);
        let result = GrpcChannel::finish_unary(
            async { Err::<tonic::Response<()>, _>(tonic::Status::deadline_exceeded("late")) },
            timeout,
        )
        .await;

        assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
    }

    #[tokio::test(start_paused = true)]
    async fn unfinished_unary_call_times_out_even_without_a_tonic_status() {
        let timeout = Duration::from_millis(25);
        let result: Result<()> = GrpcChannel::finish_unary(std::future::pending(), timeout).await;
        assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
    }

    #[tokio::test]
    async fn tonic_local_timeout_cancellation_is_reported_as_timeout() {
        let timeout = Duration::from_millis(25);
        let result = GrpcChannel::finish_unary(
            async {
                Err::<tonic::Response<()>, _>(tonic::Status::from_error(Box::new(
                    tonic::TimeoutExpired(()),
                )))
            },
            timeout,
        )
        .await;

        assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
    }

    #[tokio::test]
    async fn server_cancellation_remains_a_grpc_error() {
        // A server can send the same text as tonic's local deadline layer.
        for reason in ["server shutdown", "Timeout expired"] {
            let result = GrpcChannel::finish_unary(
                async { Err::<tonic::Response<()>, _>(tonic::Status::cancelled(reason)) },
                Duration::from_secs(1),
            )
            .await;
            assert!(matches!(
                result,
                Err(Error::Grpc { code: 1, message, .. }) if message == reason
            ));
        }
    }

    #[test]
    fn unavailable_preserves_the_numeric_code_and_original_status() {
        let status = tonic::Status::with_details(
            tonic::Code::Unavailable,
            "retry later",
            b"context".as_slice().into(),
        );
        let error = Error::from(status);
        assert!(
            matches!(&error, Error::Grpc { code: 14, message, .. } if message == "retry later")
        );
        let source = std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<tonic::Status>()
            .unwrap();
        assert_eq!(source.details(), b"context");
    }

    #[tokio::test]
    async fn connect_failure_preserves_the_channel_error() {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        let config = GrpcConfig::new(EventMeshEndpoint::new("127.0.0.1", port).unwrap());
        let Err(error) = crate::GrpcChannel::connect(config).await else {
            panic!("connected to a non-listening socket");
        };
        assert!(matches!(error, Error::GrpcTransport(_)));
        assert!(std::error::Error::source(&error)
            .unwrap()
            .is::<tonic::transport::Error>());
    }

    #[tokio::test(start_paused = true)]
    async fn connection_deadline_includes_a_stalled_connector() {
        let result = GrpcChannel::finish_connect(std::future::pending()).await;
        assert!(matches!(result, Err(Error::Timeout(d)) if d == CONNECT_TIMEOUT));
    }
}
