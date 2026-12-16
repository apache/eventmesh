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

/// A connection to the EventMesh gRPC server.
///
/// Cheaply cloneable (wraps a multiplexed tonic channel).
#[derive(Clone)]
pub(crate) struct ChannelClient {
    channel: Channel,
    pub(super) streams: StreamRegistry,
}

impl ChannelClient {
    fn new(channel: Channel) -> Self {
        Self {
            channel,
            streams: StreamRegistry::default(),
        }
    }

    /// Connect a channel on the current Tokio runtime.
    pub(crate) async fn connect(config: &GrpcConfig) -> Result<Self> {
        config.validate()?;
        Self::finish_connect(Self::endpoint(config)?.connect()).await
    }

    async fn finish_connect(
        connect: impl std::future::Future<
            Output = std::result::Result<Channel, tonic::transport::Error>,
        >,
    ) -> Result<Self> {
        // The connector's socket timeout alone does not bound DNS resolution.
        let channel = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| Error::Timeout(CONNECT_TIMEOUT))??;
        Ok(Self::new(channel))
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

    fn channel(&self) -> Channel {
        self.channel.clone()
    }

    #[cfg(test)]
    pub(crate) fn connect_lazy(config: &GrpcConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self::new(Self::endpoint(config)?.connect_lazy()))
    }

    /// Publish one event with a gRPC deadline and a local timeout.
    pub(crate) async fn publish(
        &self,
        event: PbCloudEvent,
        timeout: Duration,
    ) -> Result<PbCloudEvent> {
        let request = unary_request(event, timeout)?;
        let mut client = PublisherServiceClient::new(self.channel());
        Self::finish_unary(client.publish(request), timeout).await
    }

    /// Publish a batch of events with the same per-request gRPC deadline as
    /// [`ChannelClient::publish`].
    pub(crate) async fn batch_publish(
        &self,
        events: PbCloudEventBatch,
        timeout: Duration,
    ) -> Result<PbCloudEvent> {
        let request = unary_request(events, timeout)?;
        let mut client = PublisherServiceClient::new(self.channel());
        Self::finish_unary(client.batch_publish(request), timeout).await
    }

    /// Send a request and await the reply. `timeout` is applied as a gRPC
    /// deadline so the server can observe it; expiry surfaces as
    /// [`Error::Timeout`].
    pub(crate) async fn request_reply(
        &self,
        event: PbCloudEvent,
        timeout: Duration,
    ) -> Result<PbCloudEvent> {
        let request = unary_request(event, timeout)?;
        let mut client = PublisherServiceClient::new(self.channel());
        Self::finish_unary(client.request_reply(request), timeout).await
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
    pub(crate) async fn subscribe_webhook(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        Ok(ConsumerServiceClient::new(self.channel())
            .subscribe(event)
            .await?
            .into_inner())
    }

    /// Open a bidirectional stream subscription. The first message on the
    /// request stream should be the subscription CloudEvent.
    ///
    /// Wait at most 15 seconds for the server's response headers. This
    /// establishment timeout does not limit the lifetime of an open stream.
    /// Both current-thread and multi-thread Tokio runtimes can drive the
    /// connection while this future is awaited.
    pub(crate) async fn subscribe_stream(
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
        let mut stream_client = ConsumerServiceClient::new(self.channel());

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

    pub(crate) async fn unsubscribe(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        Ok(ConsumerServiceClient::new(self.channel())
            .unsubscribe(event)
            .await?
            .into_inner())
    }

    pub(crate) async fn heartbeat(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        Ok(HeartbeatServiceClient::new(self.channel())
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
        let _ = ChannelClient::endpoint(&config).unwrap();
    }

    #[test]
    fn ipv6_endpoint_builds_from_the_new_config() {
        let config = GrpcConfig::new(EventMeshEndpoint::new("::1", 10_205).unwrap());
        let _ = ChannelClient::endpoint(&config).unwrap();
    }

    #[tokio::test]
    async fn unary_deadline_exceeded_is_reported_as_timeout() {
        let timeout = Duration::from_millis(25);
        let result = ChannelClient::finish_unary(
            async { Err::<tonic::Response<()>, _>(tonic::Status::deadline_exceeded("late")) },
            timeout,
        )
        .await;

        assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
    }

    #[tokio::test(start_paused = true)]
    async fn unfinished_unary_call_times_out_even_without_a_tonic_status() {
        let timeout = Duration::from_millis(25);
        let result: Result<()> = ChannelClient::finish_unary(std::future::pending(), timeout).await;
        assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
    }

    #[tokio::test]
    async fn tonic_local_timeout_cancellation_is_reported_as_timeout() {
        let timeout = Duration::from_millis(25);
        let result = ChannelClient::finish_unary(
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
            let result = ChannelClient::finish_unary(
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
        let result = ChannelClient::finish_connect(std::future::pending()).await;
        assert!(matches!(result, Err(Error::Timeout(d)) if d == CONNECT_TIMEOUT));
    }
}
