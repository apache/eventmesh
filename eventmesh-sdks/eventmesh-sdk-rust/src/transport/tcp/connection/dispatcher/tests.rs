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
