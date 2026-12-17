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

use std::sync::Arc;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::*;
use crate::config::Endpoint;
use crate::transport::tcp::frame::{Header, PackageBody};

#[tokio::test]
async fn failed_ack_retires_the_socket_but_preserves_the_matched_reply() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let _peer = listener.accept().await.unwrap();
    // Fail the ACK locally without racing a remote disconnect.
    socket.shutdown().await.unwrap();

    let mut dispatcher = RpcDispatcher::new();
    let (tx, mut rx) = oneshot::channel();
    let cmd = Command::ResponseToClient;
    assert!(dispatcher.register(Arc::new((1, cmd, "request".into())), tx));
    let cancel = CancellationToken::new();
    let mut driver = SocketDriver {
        framed: Framed::new(socket, TcpCodec::new()),
        generation: 1,
        cancel: cancel.clone(),
        shutdown: &CancellationToken::new(),
        stop_reconnect: &CancellationToken::new(),
        state: &Mutex::new(ConnectionState {
            generation: 1,
            phase: SocketPhase::Ready,
            socket_cancel: cancel,
            publish_gate: None,
            delivery_failure: None,
            deliveries: Default::default(),
        }),
        config: &TcpConfig::new(Endpoint::new("127.0.0.1", addr.port()).unwrap()),
        channels: &mut DriverChannels {
            outbound_rx: mpsc::channel(1).1,
            pending_cancel_rx: mpsc::unbounded_channel().1,
            inbound_tx: mpsc::channel(1).0,
        },
        dispatcher: &mut dispatcher,
        is_producer: true,
    };
    let reply = Package {
        header: Header::new(cmd, "request"),
        body: PackageBody::Text("pong".into()),
    };
    let exit = driver.handle_inbound(reply).await;
    assert!(matches!(exit, Some(IoExitReason::IoError(Error::Io(_)))));
    let received = rx.try_recv().unwrap().unwrap();
    assert!(matches!(received.body, PackageBody::Text(body) if body == "pong"));
}
