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

//! gRPC 订阅的后台心跳调度逻辑。

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tonic::Code;
use tracing::warn;

use super::subscription::{StreamSubscriptions, WebhookSubscriptions};
use crate::error::{Error, Result};

const MAX_INITIAL_DELAY: Duration = Duration::from_secs(10);

pub(super) fn retryable(error: &Error) -> bool {
    match error {
        Error::Timeout(_) | Error::GrpcTransport(_) | Error::Io(_) => true,
        // HTTP/2 流被 reset 时，tonic 也可能上报为 Cancelled、Internal 或 Unknown；
        // 遇到这类错误保留心跳循环，留待下一拍重试。
        Error::Grpc { code, .. } => matches!(
            Code::from(*code),
            Code::Unavailable
                | Code::DeadlineExceeded
                | Code::ResourceExhausted
                | Code::Aborted
                | Code::Cancelled
                | Code::Internal
                | Code::Unknown
        ),
        _ => false,
    }
}

// 只有调度节奏和重试策略是共用的；流式与 Webhook 消费者各自维护适合自身传输模式的
// 订阅状态与重放操作。
pub(super) enum Subscriptions {
    Stream(Arc<StreamSubscriptions>),
    Webhook(Arc<WebhookSubscriptions>),
}

impl Subscriptions {
    async fn heartbeat(&self) -> Result<()> {
        match self {
            Self::Stream(stream) => stream.heartbeat().await,
            Self::Webhook(webhooks) => webhooks.heartbeat().await,
        }
    }

    pub(super) fn spawn(self) -> Result<JoinHandle<Result<()>>> {
        let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
            Error::Config("gRPC consumer construction requires an active Tokio runtime".into())
        })?;
        Ok(runtime.spawn(self.run(tokio::time::Instant::now())))
    }

    async fn run(self, started: tokio::time::Instant) -> Result<()> {
        // 一旦心跳遇到致命错误，必须联动停掉正在等输入的流驱动任务。
        let control = match &self {
            Self::Stream(stream) => &stream.control,
            Self::Webhook(webhooks) => &webhooks.control,
        };
        let shutdown = &control.shutdown;
        let _stop_driver = shutdown.clone().drop_guard();
        let period = control.channel.config.heartbeat_interval();
        let mut interval =
            tokio::time::interval_at(started + period.min(MAX_INITIAL_DELAY), period);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                _ = interval.tick() => {}
            }
            // 取消信号可以立即打断等锁、RPC 调用以及流背压；
            // 优雅关闭会先排空这把控制锁再取消。
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                result = self.heartbeat() => result,
            };
            match result {
                Ok(()) => {}
                Err(error) if retryable(&error) => {
                    warn!(%error, "gRPC heartbeat or replay failed, retrying on next heartbeat");
                }
                Err(error) => return Err(error),
            }
        }
    }
}
