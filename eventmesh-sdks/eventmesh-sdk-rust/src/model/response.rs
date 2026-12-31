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

//! 服务端响应模型。

/// 服务端针对单发、批量发布、订阅、退订及心跳等操作返回的通用响应。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublishResponse {
    transport: &'static str,
    /// 数字状态码（对应 `status_code` 属性），`0` 表示成功。
    pub code: Option<i64>,
    /// 服务端返回的可读响应描述。
    pub message: Option<String>,
    /// 服务端响应时间戳（Unix 纪元以来的毫秒数）。
    pub time: Option<i64>,
}

impl PublishResponse {
    pub fn new(
        transport: &'static str,
        code: Option<i64>,
        message: Option<String>,
        time: Option<i64>,
    ) -> Self {
        Self {
            transport,
            code,
            message,
            time,
        }
    }

    /// 判断服务端是否明确返回了成功状态（即 `code == Some(0)`）。
    ///
    /// 缺失或无法解析的状态码一律视为**失败**而非成功，防止损坏或不完整的响应被误判为 `Ok`。
    pub fn is_success(&self) -> bool {
        self.code == Some(0)
    }

    /// 控制指令和发布回执必须收到明确的成功状态码，否则转为协议错误或服务端错误。
    #[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
    pub(crate) fn ensure_success(&self, fallback: &str) -> crate::Result<()> {
        if self.is_success() {
            return Ok(());
        }
        let code = self
            .code
            .and_then(|code| i32::try_from(code).ok())
            .ok_or_else(|| crate::Error::Protocol {
                transport: self.transport,
                message: format!("{fallback}: missing or invalid response code"),
            })?;
        Err(crate::Error::Server {
            code,
            message: self.message.clone().unwrap_or_else(|| fallback.to_owned()),
        })
    }
}

impl std::fmt::Display for PublishResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "PublishResponse(code={:?}, msg={:?}, time={:?})",
            self.code, self.message, self.time
        )
    }
}

#[cfg(test)]
mod tests;
