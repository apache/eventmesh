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

//! EventMesh Rust SDK 端到端测试套件。
//!
//! 这些测试会通过 `docker compose`（`rocketmq` profile）拉起 EventMesh Runtime，
//! 并针对真实服务端验证 **gRPC**、**HTTP** 和 **TCP** 的生产者与消费者功能。
//!
//! 整个测试套件放在 `e2e` feature 后面，确保普通的 `cargo test` 绝不会触发 Docker：
//!
//! ```bash
//! cargo test --features e2e
//! ```
//!
//! 启用 `e2e` feature 会自动带出全部传输层（`grpc`、`http`、`tcp`），
//! 所以只传这一个开关就能编译整套测试。
//!
//! 如果想连到已经启动好的服务端、跳过自动拉起容器，请设置 `EVENTMESH_E2E_EXTERNAL=1`。
//! 当既没有 Docker 也没有可用服务端时，测试默认直接失败，防止漏测却显示通过（假绿）。
//!
//! 仅在本地做编译或冒烟检查、确实需要跳过运行时检查时，才可设置
//! `EVENTMESH_E2E_ALLOW_SKIP=1`。正式发布 CI 严禁开启这个后门开关。

#![cfg(feature = "e2e")]

mod grpc_cloud_events;
mod grpc_concurrent_dispatch;
mod grpc_webhook;
mod harness;
mod http_cloud_events;
mod http_publish;
mod http_subscribe;
#[cfg(feature = "interop_e2e")]
mod interop;
mod publish;
mod request_reply;
mod runtime;
mod subscribe;
mod tcp_cloud_events;
mod tcp_publish;
mod tcp_reconnect;
mod tcp_request_reply;
mod tcp_subscribe;

/// 端到端测试的前置守卫：继续执行前先确认 Runtime 可用。
///
/// 缺少 Runtime 默认直接判定失败。`EVENTMESH_E2E_ALLOW_SKIP=1` 是仅供本地使用的
/// 显式逃生开关，适用于只想验证 E2E 用例编译的场景。
macro_rules! require_runtime {
    () => {
        if !crate::runtime::ensure_runtime() {
            if !crate::runtime::allow_skip() {
                panic!("EventMesh runtime is not available; set EVENTMESH_E2E_ALLOW_SKIP=1 only when skipping is intentional");
            }
            return;
        }
    };
}
pub(crate) use require_runtime;
