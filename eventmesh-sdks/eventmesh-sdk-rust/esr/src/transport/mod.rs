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

//! 内部传输层实现与协议编解码器。
//!
//! 对外暴露的客户端会委托给具体的 Producer 和 Consumer 实现。
//! 每种传输协议只暴露其底层协议真正支持的操作。

pub(crate) mod task;

#[cfg(feature = "grpc")]
pub mod grpc;

#[cfg(feature = "http-client")]
pub mod http;

#[cfg(feature = "tcp")]
pub mod tcp;

mod metadata;
mod validation;

pub(crate) use metadata::decode_native_message;
pub(crate) use validation::validate_extension_name;

#[cfg(all(test, feature = "grpc", feature = "http-client", feature = "tcp"))]
mod forwarding_tests;

#[cfg(all(test, feature = "grpc", feature = "http-client", feature = "tcp"))]
mod ttl_tests;

#[cfg(all(
    test,
    feature = "grpc",
    feature = "tcp",
    feature = "http-server",
    feature = "cloud_events"
))]
mod regression_tests;
