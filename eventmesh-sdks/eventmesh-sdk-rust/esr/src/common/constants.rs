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

//! 跨协议共享的 SDK 常量定义。

/// 默认消息过期时间 TTL（单位：毫秒，与 Java SDK 保持一致）。
pub const DEFAULT_MESSAGE_TTL: i32 = 4_000;

/// 流式订阅在注册时上报的占位 URL（服务端会把当前 gRPC 流本身当作投递通道）。
#[cfg(feature = "grpc")]
pub const SDK_STREAM_URL: &str = "grpc_stream";

/// 常见的 `datacontenttype` 媒体类型常量。
#[cfg(feature = "grpc")]
pub struct DataContentType;
#[cfg(feature = "grpc")]
impl DataContentType {
    pub const TEXT_PLAIN: &str = "text/plain";
    pub const JSON: &str = "application/json";
    pub const XML: &str = "application/xml";
    pub const PROTOBUF: &str = "application/protobuf";
}
