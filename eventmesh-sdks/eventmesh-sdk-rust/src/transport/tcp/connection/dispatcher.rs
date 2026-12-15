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

//! Request-response correlation for the TCP transport.

use std::collections::{hash_map::Entry, HashMap};
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

use crate::error::{Error, Result};

use super::super::codec::EncodedFrame;
use super::super::frame::{Command, Package};

/// Responses match by generation, command and sequence. Cancellation also
/// checks the allocation identity to distinguish callers with identical keys.
pub(super) type PendingKey = Arc<(u64, Command, String)>;

pub(super) enum OutboundCommand {
    Send(Package),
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

/// Owns all pending requests. It is driven exclusively by `SocketDriver`, so
/// request correlation never requires a shared map or an asynchronous lock.
pub(super) struct RpcDispatcher {
    pending: HashMap<PendingKey, oneshot::Sender<Result<Package>>>,
}

impl RpcDispatcher {
    pub(super) fn new() -> Self {
        Self {
            pending: HashMap::new(),
        }
    }

    /// Register a request immediately before the driver writes it. A caller
    /// cancelled while its command was queued is detected without touching the
    /// socket.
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

/// Emits a non-blocking cancellation command when an `io()` future is
/// dropped. The dispatcher remains the only owner of the pending map.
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
mod tests {
    use super::*;

    #[test]
    fn colliding_rpc_and_late_cancellation_cannot_steal_a_response() {
        let mut dispatcher = RpcDispatcher::new();
        let cmd = Command::ResponseToClient;
        let original = Arc::new((1, cmd, "same".to_owned()));
        let duplicate = Arc::new((*original).clone());
        let (tx, mut rx) = oneshot::channel();
        let (other, mut error) = oneshot::channel();
        assert!(dispatcher.register(original.clone(), tx));
        assert!(!dispatcher.register(duplicate.clone(), other));
        assert!(matches!(error.try_recv(), Ok(Err(Error::Tcp(_)))));
        dispatcher.cancel(&duplicate);
        let original_reply = dispatcher.take_response(1, cmd, "same".into()).unwrap();
        let package = Package::new(super::super::super::frame::Header::new(cmd, "same"));
        original_reply.send(Ok(package)).unwrap();
        assert_eq!(
            rx.try_recv().unwrap().unwrap().header.seq.as_deref(),
            Some("same")
        );

        let (tx, _rx) = oneshot::channel();
        assert!(dispatcher.register(duplicate.clone(), tx));
        dispatcher.cancel(&original);
        assert_eq!(dispatcher.pending.len(), 1);
        dispatcher.cancel(&duplicate);
        assert!(dispatcher.pending.is_empty());
    }

    #[test]
    fn cancelled_request_ignores_a_response_before_the_cancel_command_arrives() {
        let mut dispatcher = RpcDispatcher::new();
        let cmd = Command::ResponseToClient;
        let key = Arc::new((1, cmd, "late".to_owned()));
        let (tx, rx) = oneshot::channel();
        assert!(dispatcher.register(key.clone(), tx));
        drop(rx);
        assert!(dispatcher.take_response(1, cmd, "late".into()).is_none());
        dispatcher.cancel(&key);
        assert!(dispatcher.pending.is_empty());
    }
}
