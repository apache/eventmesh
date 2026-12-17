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

use super::*;
use crate::config::{Endpoint as EventMeshEndpoint, GrpcConfig};
use crate::Error;

impl GrpcChannel {
    pub(crate) fn connect_lazy(config: GrpcConfig) -> Result<Self> {
        config.validate()?;
        let channel = Self::endpoint(&config)?.connect_lazy();
        Ok(Self::new(config, channel))
    }
}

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
    assert!(matches!(&error, Error::Grpc { code: 14, message, .. } if message == "retry later"));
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
