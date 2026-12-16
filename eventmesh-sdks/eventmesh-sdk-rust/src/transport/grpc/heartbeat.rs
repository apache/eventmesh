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

//! Background scheduling for gRPC subscriptions.

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tonic::Code;
use tracing::warn;

use super::subscription::Subscriptions;
use crate::error::{Error, Result};

const HEARTBEAT_INITIAL_DELAY: Duration = Duration::from_secs(10);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

fn retryable(error: &Error) -> bool {
    match error {
        Error::Timeout(_) | Error::GrpcTransport(_) | Error::Io(_) => true,
        // Tonic can also report a reset HTTP/2 stream as Cancelled, Internal
        // or Unknown. Keep the next tick active for those failures.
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

pub(super) fn spawn(subscriptions: Arc<Subscriptions>) -> Result<JoinHandle<Result<()>>> {
    let runtime = tokio::runtime::Handle::try_current().map_err(|_| {
        Error::Config("gRPC consumer construction requires an active Tokio runtime".into())
    })?;
    let first_tick = tokio::time::Instant::now() + HEARTBEAT_INITIAL_DELAY;
    Ok(runtime.spawn(async move {
        // A terminal error must also stop a stream driver waiting on input.
        let shutdown = &subscriptions.shutdown;
        let _stop_driver = shutdown.clone().drop_guard();
        let mut interval = tokio::time::interval_at(first_tick, HEARTBEAT_INTERVAL);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                _ = interval.tick() => {}
            }
            // Cancellation interrupts lock acquisition, RPCs and stream
            // backpressure. A graceful close first drains this control lock.
            let result = tokio::select! {
                biased;
                _ = shutdown.cancelled() => return Ok(()),
                result = subscriptions.heartbeat() => result,
            };
            match result {
                Ok(()) => {}
                Err(error) if retryable(&error) => {
                    warn!(%error, "gRPC heartbeat or replay failed, retrying on next heartbeat");
                }
                Err(error) => return Err(error),
            }
        }
    }))
}
