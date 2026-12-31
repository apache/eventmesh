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

//! 对外公开的客户端配置类型。
//!
//! 各传输层直接使用这里的配置：把对应的配置对象传给传输层句柄（`HttpClient`、`TcpClient`、
//! `GrpcChannel`），并在创建具体生产者/消费者角色时传入组名。gRPC 流式消费者还需额外传入
//! [`GrpcConsumerOptions`]。

mod client;

#[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
pub(crate) use client::validate_group;

pub use client::{
    Credentials, Endpoint, EndpointSet, GrpcConfig, GrpcConsumerOptions, HttpConfig, Identity,
    LoadBalance, ReconnectPolicy, TcpConfig, DEFAULT_GRPC_REQUEST_TIMEOUT,
    DEFAULT_HEARTBEAT_INTERVAL, DEFAULT_HTTP_REQUEST_TIMEOUT, DEFAULT_TCP_CONNECT_TIMEOUT,
    DEFAULT_TCP_CONTROL_TIMEOUT, DEFAULT_TCP_REQUEST_TIMEOUT,
};
