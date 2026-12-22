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

//! TCP 传输层的请求-响应关联（correlation）调度器。

use std::collections::{hash_map::Entry, HashMap};
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

use crate::error::{Error, Result};

use super::super::codec::EncodedFrame;
use super::super::frame::{Command, Package};

/// 响应按连接代际（generation）、命令类型和序列号（`seq`）进行匹配。
/// 取消挂起请求时还会核对 `Arc` 指针身份，以区分 key 相同的不同调用方。
pub(super) type PendingKey = Arc<(u64, Command, String)>;

pub(super) enum OutboundCommand {
    SendAndFlush {
        frame: EncodedFrame,
        completion_tx: oneshot::Sender<Result<()>>,
    },
    Request {
        frame: EncodedFrame,
        key: PendingKey,
        response_tx: oneshot::Sender<Result<Package>>,
    },
}

/// 持有所有在途（pending）请求。由于完全由 `SocketDriver` 独占驱动，
/// 请求-响应匹配不需要共享 map，也无需加异步锁。
pub(super) struct RpcDispatcher {
    pending: HashMap<PendingKey, oneshot::Sender<Result<Package>>>,
}

impl RpcDispatcher {
    pub(super) fn new() -> Self {
        Self {
            pending: HashMap::new(),
        }
    }

    /// 在 driver 真正写出帧之前注册挂起请求。如果调用方在排队期间就已取消，
    /// 这里会直接跳过，不会去碰 socket。
    pub(super) fn register(
        &mut self,
        key: PendingKey,
        response_tx: oneshot::Sender<Result<Package>>,
    ) -> bool {
        if response_tx.is_closed() {
            return false;
        }
        match self.pending.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(response_tx);
                true
            }
            Entry::Occupied(_) => {
                let _ = response_tx.send(Err(Error::Tcp("duplicate TCP request sequence".into())));
                false
            }
        }
    }

    pub(super) fn take_response(
        &mut self,
        generation: u64,
        command: Command,
        seq: String,
    ) -> Option<oneshot::Sender<Result<Package>>> {
        self.pending
            .remove(&(generation, command, seq))
            .filter(|sender| !sender.is_closed())
    }

    pub(super) fn cancel(&mut self, key: &PendingKey) {
        if self
            .pending
            .get_key_value(key)
            .is_some_and(|(owner, _)| Arc::ptr_eq(owner, key))
        {
            self.pending.remove(key);
        }
    }

    pub(super) fn connection_lost(&mut self) {
        self.pending.clear();
    }
}

/// 当 `io()` future 被 drop 时发送一条非阻塞取消通知，
/// 保持 pending map 始终由 dispatcher 独占。
pub(super) struct PendingCancellation {
    key: Option<PendingKey>,
    cancel_tx: mpsc::UnboundedSender<PendingKey>,
}

impl PendingCancellation {
    pub(super) fn new(key: PendingKey, cancel_tx: mpsc::UnboundedSender<PendingKey>) -> Self {
        Self {
            key: Some(key),
            cancel_tx,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.key = None;
    }
}

impl Drop for PendingCancellation {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let _ = self.cancel_tx.send(key);
        }
    }
}

#[cfg(test)]
mod tests;
