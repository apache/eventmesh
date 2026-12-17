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

//! Public client configuration.
//!
//! Every transport consumes these types directly: pass the matching config to
//! a transport handle (`HttpClient`, `TcpClient`, `GrpcChannel`) and pass the
//! group name when creating each role. gRPC streams take [`GrpcConsumerOptions`].

mod client;

#[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
pub(crate) use client::validate_group;

pub use client::{
    Credentials, Endpoint, EndpointSet, GrpcConfig, GrpcConsumerOptions, HttpConfig, Identity,
    LoadBalance, ReconnectPolicy, TcpConfig, DEFAULT_GRPC_REQUEST_TIMEOUT,
    DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_HTTP_REQUEST_TIMEOUT, DEFAULT_TCP_CONNECT_TIMEOUT,
    DEFAULT_TCP_CONTROL_TIMEOUT, DEFAULT_TCP_REQUEST_TIMEOUT,
};
