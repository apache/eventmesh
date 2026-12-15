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

//! Server response type.

/// The response returned by the broker for fire-and-forget publish / batch
/// publish / subscribe / unsubscribe / heartbeat operations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublishResponse {
    transport: &'static str,
    /// Numeric response code (`status_code` attribute). `0` means success.
    pub code: Option<i64>,
    /// Human-readable response message.
    pub message: Option<String>,
    /// Server response timestamp in milliseconds since the Unix epoch.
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

    /// Whether the server explicitly reported success (`code == Some(0)`).
    ///
    /// A missing or unparseable code is treated as **failure**, not success,
    /// so that garbled / incomplete responses can never masquerade as `Ok`.
    pub fn is_success(&self) -> bool {
        self.code == Some(0)
    }

    /// Control operations and publish receipts require an explicit status.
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
mod tests {
    use super::*;

    #[test]
    fn success_only_when_explicit_zero() {
        assert!(PublishResponse::new("grpc", Some(0), None, None).is_success());
        assert!(!PublishResponse::new("grpc", Some(1), None, None).is_success());
    }

    #[test]
    fn missing_code_is_not_success() {
        assert!(!PublishResponse::new("grpc", None, None, None).is_success());
        assert!(!PublishResponse::default().is_success());
    }
}
