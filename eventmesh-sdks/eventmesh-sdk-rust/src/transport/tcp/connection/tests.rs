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
use std::time::Duration;

use super::*;
use crate::config::{Endpoint, ReconnectPolicy, TcpConfig};
use crate::model::EventMeshMessage;
use crate::transport::tcp::codec::TcpCodec;
use crate::transport::tcp::frame::{Command, Header, Package, PackageBody};

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::codec::Framed;

fn queued_broadcast() -> (OutboundCommand, oneshot::Receiver<Result<()>>) {
    let (completion_tx, completion_rx) = oneshot::channel();
    let frame = EncodedFrame::new(message::package(Command::BroadcastMessageToServer)).unwrap();
    (
        OutboundCommand::SendAndFlush {
            frame,
            completion_tx,
        },
        completion_rx,
    )
}

fn blocked_test_connection_with_timeout(
    control_timeout: Duration,
) -> (Arc<TcpConnection>, mpsc::Receiver<OutboundCommand>) {
    let (outbound_tx, outbound_rx) = mpsc::channel(1);
    outbound_tx.try_send(queued_broadcast().0).unwrap();
    let (pending_cancel_tx, _pending_cancel_rx) = mpsc::unbounded_channel();
    let shutdown = CancellationToken::new();
    let cancel = shutdown.child_token();

    let connection = TcpConnection {
        outbound_tx,
        pending_cancel_tx,
        state: Arc::new(Mutex::new(ConnectionState {
            generation: 0,
            phase: SocketPhase::Connected,
            socket_cancel: cancel.child_token(),
            publish_gate: None,
            delivery_failure: None,
            deliveries: Default::default(),
        })),
        stop_reconnect: cancel.child_token(),
        reconnect_enabled: true,
        shutdown,
        cancel,
        control_timeout,
        max_event_size: None,
        join: Mutex::new(BackgroundTask::new(tokio::spawn(async { Ok(()) }))),
    };
    (Arc::new(connection), outbound_rx)
}

fn blocked_test_connection() -> (Arc<TcpConnection>, mpsc::Receiver<OutboundCommand>) {
    blocked_test_connection_with_timeout(Duration::from_secs(5))
}

#[tokio::test]
async fn join_preserves_both_replay_and_connection_failures() {
    let (connection, _outbound) = blocked_test_connection();
    *connection.join.lock().await = BackgroundTask::new(tokio::spawn(async {
        Err(Error::ChannelClosed("socket stopped".into()))
    }));
    let mut driver = BackgroundTask::new(tokio::spawn(async {
        Err(Error::TcpReplay {
            operation: crate::TcpReplayOperation::Listen,
            source: Box::new(Error::Server {
                code: 17,
                message: "rejected".into(),
            }),
        })
    }));
    let error = connection.join_driver(&mut driver).await.unwrap_err();
    assert!(
        matches!(
            &error,
            Error::Cleanup { operation, shutdown }
                if matches!(**operation, Error::TcpReplay { .. })
                    && matches!(**shutdown, Error::ChannelClosed(_))
        ),
        "{error:?}"
    );
    assert!(std::error::Error::source(&error).is_some());
}

#[tokio::test(start_paused = true)]
async fn cancelled_wait_preserves_the_connection_error_after_shutdown() {
    let (mut connection, _outbound) = blocked_test_connection();
    let (release, released) = oneshot::channel::<()>();
    *Arc::get_mut(&mut connection).unwrap().join.get_mut() =
        BackgroundTask::new(tokio::spawn(async move {
            released.await.unwrap();
            Err(Error::ChannelClosed("socket stopped".into()))
        }));
    connection.shutdown();
    for _ in 0..2 {
        assert!(
            tokio::time::timeout(Duration::from_secs(1), connection.wait_for_shutdown())
                .await
                .is_err()
        );
    }
    release.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), connection.wait_for_shutdown())
        .await
        .unwrap();
    assert!(matches!(result, Err(Error::ChannelClosed(_))));
}

async fn simulate_teardown(
    conn: &TcpConnection,
    outbound_rx: &mut mpsc::Receiver<OutboundCommand>,
) {
    let mut state = conn.state.lock().await;
    state.retire_socket();
    while outbound_rx.try_recv().is_ok() {}
}

#[tokio::test]
async fn blocked_send_cannot_enqueue_after_teardown() {
    let (conn, mut outbound_rx) = blocked_test_connection();
    let sender = {
        let conn = Arc::clone(&conn);
        tokio::spawn(async move {
            conn.send_and_flush(message::package(Command::BroadcastMessageToServer))
                .await
        })
    };
    tokio::task::yield_now().await;

    simulate_teardown(&conn, &mut outbound_rx).await;

    assert!(matches!(
        sender.await.unwrap(),
        Err(Error::ChannelClosed(_))
    ));
    assert!(matches!(
        outbound_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn blocked_io_cannot_register_or_enqueue_after_teardown() {
    let (conn, mut outbound_rx) = blocked_test_connection();
    let sender = {
        let conn = Arc::clone(&conn);
        tokio::spawn(async move {
            conn.io(
                Package::new(Header::new(Command::RequestToServer, "stale")),
                Duration::from_secs(5),
            )
            .await
        })
    };
    tokio::task::yield_now().await;

    simulate_teardown(&conn, &mut outbound_rx).await;

    assert!(matches!(
        sender.await.unwrap(),
        Err(Error::ChannelClosed(_))
    ));
    assert!(matches!(
        outbound_rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn blocked_io_uses_one_timeout_for_queue_capacity_and_response() {
    let (conn, _outbound_rx) = blocked_test_connection();
    let timeout = Duration::from_millis(20);

    let result = tokio::time::timeout(
        Duration::from_secs(1),
        conn.io(
            Package::new(Header::new(Command::RequestToServer, "blocked")),
            timeout,
        ),
    )
    .await
    .expect("queue wait must respect the request timeout");

    assert!(matches!(
        result,
        Err(Error::Timeout(value)) if value == timeout
    ));
}

#[tokio::test]
async fn queue_wait_consumes_the_response_timeout_budget() {
    let (conn, mut outbound_rx) = blocked_test_connection();
    let request_timeout = Duration::from_millis(200);
    let request = {
        let conn = Arc::clone(&conn);
        tokio::spawn(async move {
            conn.io(
                Package::new(Header::new(Command::RequestToServer, "delayed")),
                request_timeout,
            )
            .await
        })
    };

    tokio::time::sleep(Duration::from_millis(120)).await;
    let _occupied = outbound_rx.recv().await.expect("occupied queue entry");

    let result = tokio::time::timeout(Duration::from_millis(150), request)
        .await
        .expect("response wait must use only the original deadline's remaining time")
        .expect("request task must not panic");
    assert!(matches!(
        result,
        Err(Error::Timeout(value)) if value == request_timeout
    ));
}

#[tokio::test]
async fn blocked_broadcast_uses_the_outbound_timeout() {
    let timeout = Duration::from_millis(20);
    let (conn, _outbound_rx) = blocked_test_connection_with_timeout(timeout);

    let result = tokio::time::timeout(
        Duration::from_secs(1),
        conn.send_and_flush(message::package(Command::BroadcastMessageToServer)),
    )
    .await
    .expect("queue wait must respect the outbound timeout");

    assert!(matches!(
        result,
        Err(Error::Timeout(value)) if value == timeout
    ));
}

#[tokio::test(start_paused = true)]
async fn send_and_flush_shares_one_timeout_for_queueing_and_completion() {
    let timeout = Duration::from_millis(100);
    let (conn, mut outbound_rx) = blocked_test_connection_with_timeout(timeout);
    let sender = tokio::spawn(async move {
        conn.send_and_flush(message::package(Command::BroadcastMessageToServer))
            .await
    });
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(60)).await;
    let _occupied = outbound_rx.recv().await.unwrap();
    // Retain the command without completing its write, so both queueing
    // and completion consume the same caller-side timeout budget.
    let _broadcast = outbound_rx.recv().await.unwrap();
    assert!(
        !sender.is_finished(),
        "enqueueing alone must not complete the send"
    );
    tokio::time::advance(Duration::from_millis(40)).await;
    let result = tokio::time::timeout(Duration::from_millis(1), sender)
        .await
        .expect("completion must use the original deadline")
        .unwrap();
    assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
}

#[tokio::test(start_paused = true)]
async fn delivery_ack_uses_the_reply_write_deadline() {
    let timeout = Duration::from_millis(100);
    let (conn, mut outbound_rx) = blocked_test_connection_with_timeout(timeout);
    let _occupied = outbound_rx.recv().await.unwrap();
    let sender = tokio::spawn(async move {
        conn.finish_delivery(
            0,
            Some(EncodedFrame::new(message::package(Command::ResponseToServer)).unwrap()),
            EncodedFrame::new(message::package(Command::RequestToClientAck)).unwrap(),
        )
        .await
    });
    let OutboundCommand::SendAndFlush { completion_tx, .. } = outbound_rx.recv().await.unwrap()
    else {
        panic!("expected reply flush");
    };
    tokio::time::advance(Duration::from_millis(60)).await;
    completion_tx.send(Ok(())).unwrap();
    let _ack = outbound_rx.recv().await.unwrap();
    let result = tokio::time::timeout(Duration::from_millis(45), sender)
        .await
        .expect("ACK must not start a fresh timeout")
        .unwrap();
    assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
}

#[tokio::test]
async fn shutdown_wakes_a_sender_waiting_for_write_completion() {
    let (conn, mut outbound_rx) = blocked_test_connection();
    let _occupied = outbound_rx.recv().await.unwrap();
    let sender = {
        let conn = Arc::clone(&conn);
        tokio::spawn(async move {
            conn.send_and_flush(message::package(Command::BroadcastMessageToServer))
                .await
        })
    };
    let _broadcast = outbound_rx.recv().await.unwrap();

    conn.shutdown();
    tokio::time::timeout(Duration::from_secs(1), conn.wait_for_shutdown())
        .await
        .expect("waiting for write completion must not hold the lifecycle lock")
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), sender)
        .await
        .expect("shutdown must interrupt the completion wait")
        .unwrap();
    assert!(matches!(result, Err(Error::ChannelClosed(_))));
}

#[tokio::test]
async fn cancellation_wakes_a_sender_waiting_for_queue_capacity() {
    let (conn, _outbound_rx) = blocked_test_connection();
    let sender = {
        let conn = Arc::clone(&conn);
        tokio::spawn(async move {
            conn.send_and_flush(message::package(Command::BroadcastMessageToServer))
                .await
        })
    };
    tokio::task::yield_now().await;

    conn.cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(1), sender)
        .await
        .expect("cancellation must wake the blocked sender")
        .expect("sender task must not panic");

    assert!(matches!(result, Err(Error::ChannelClosed(_))));
}

#[tokio::test]
async fn shutdown_does_not_wait_for_a_full_outbound_queue() {
    let (conn, _outbound_rx) = blocked_test_connection();

    conn.shutdown();
    tokio::time::timeout(Duration::from_secs(1), conn.wait_for_shutdown())
        .await
        .expect("shutdown must not wait for outbound queue capacity")
        .unwrap();

    assert!(conn.cancel.is_cancelled());
}

#[tokio::test]
async fn hello_response_wait_uses_the_control_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
        .with_connect_timeout(Duration::from_secs(1))
        .with_control_timeout(Duration::from_millis(20))
        .with_heartbeat_interval(Duration::from_secs(60))
        .with_reconnect(ReconnectPolicy::default().with_max_retries(0));
    let user_agent = UserAgent::from_role(&config, "g", "pub").unwrap();

    let result = TcpConnection::connect(config, user_agent).await;
    assert!(matches!(
        result,
        Err(Error::Timeout(timeout)) if timeout == Duration::from_millis(20)
    ));
    server.abort();
}

/// Dropping the entire `io()` future must notify the driver to remove its
/// pending entry. A late RESPONSE_TO_CLIENT is therefore orphaned and must
/// not be ACKed as though a caller were still waiting for it.
#[tokio::test]
async fn externally_cancelled_io_removes_driver_pending_entry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (request_seen_tx, request_seen_rx) = oneshot::channel();
    let (send_late_response_tx, send_late_response_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut framed = Framed::new(stream, TcpCodec::new());

        let hello = framed.next().await.unwrap().unwrap();
        assert_eq!(hello.header.cmd, Command::HelloRequest);
        framed
            .send(Package::new(Header::new(Command::HelloResponse, "hello")))
            .await
            .unwrap();

        let request = framed.next().await.unwrap().unwrap();
        assert_eq!(request.header.cmd, Command::RequestToServer);
        let seq = request.header.seq.unwrap_or_default();
        let _ = request_seen_tx.send(());
        let _ = send_late_response_rx.await;

        // Give the driver a chance to receive the cancellation command
        // emitted synchronously when the request future was dropped.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        framed
            .send(Package::new(Header::new(Command::ResponseToClient, seq)))
            .await
            .unwrap();

        // A leaked pending entry would make the client ACK this response.
        // An orphan response is dropped by a default producer connection.
        tokio::time::timeout(Duration::from_millis(100), framed.next())
            .await
            .is_err()
    });

    let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
        .with_control_timeout(Duration::from_secs(1))
        .with_heartbeat_interval(Duration::from_secs(60))
        .with_reconnect(ReconnectPolicy::default().with_max_retries(0));
    let user_agent = UserAgent::from_role(&config, "g", "pub").unwrap();
    let (conn, _, _) = TcpConnection::connect(config, user_agent)
        .await
        .expect("connect");

    let request = {
        let conn = Arc::clone(&conn);
        tokio::spawn(async move {
            conn.io(
                Package::new(Header::new(Command::RequestToServer, "cancel-me")),
                Duration::from_secs(30),
            )
            .await
        })
    };
    request_seen_rx
        .await
        .expect("server did not receive request");
    request.abort();
    let _ = request.await;
    let _ = send_late_response_tx.send(());

    assert!(server.await.expect("server task failed"));
    conn.shutdown();
    let _ = conn.wait_for_shutdown().await;
}

#[tokio::test]
async fn failed_flush_reports_the_socket_error_to_both_sender_and_supervisor() {
    use super::dispatcher::RpcDispatcher;
    use super::driver::{IoExitReason, SocketDriver};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut socket = TcpStream::connect(addr).await.unwrap();
    let _peer = listener.accept().await.unwrap();
    socket.shutdown().await.unwrap();

    let (connection, _) = blocked_test_connection();
    let (outbound, outbound_rx) = mpsc::channel(1);
    let (_cancel, pending_cancel_rx) = mpsc::unbounded_channel();
    let (command, completion) = queued_broadcast();
    outbound.try_send(command).unwrap();
    let driver = SocketDriver {
        framed: Framed::new(socket, TcpCodec::new()),
        generation: 0,
        cancel: CancellationToken::new(),
        shutdown: &connection.cancel,
        stop_reconnect: &connection.stop_reconnect,
        state: &connection.state,
        config: &TcpConfig::new(Endpoint::new("127.0.0.1", addr.port()).unwrap()),
        channels: &mut DriverChannels {
            outbound_rx,
            pending_cancel_rx,
            inbound_tx: mpsc::channel(1).0,
        },
        dispatcher: &mut RpcDispatcher::new(),
        is_producer: true,
    };
    let IoExitReason::IoError(Error::Io(original)) = driver.run().await else {
        panic!("driver lost the I/O error");
    };
    let Err(Error::Io(reported)) = completion.await.unwrap() else {
        panic!("sender lost the I/O error");
    };
    assert_eq!(reported.kind(), original.kind());
    assert_eq!(reported.raw_os_error(), original.raw_os_error());
}

#[tokio::test]
async fn ready_ack_and_heartbeat_make_progress_with_a_full_write_queue() {
    use super::dispatcher::RpcDispatcher;
    use super::driver::{IoExitReason, SocketDriver};
    use tokio::net::TcpStream;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let socket = TcpStream::connect(addr).await.unwrap();
    let mut peer = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
    let config = TcpConfig::new(Endpoint::new("127.0.0.1", addr.port()).unwrap())
        .with_heartbeat_interval(Duration::from_secs(1));
    let (outbound, outbound_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (_cancel, pending_cancel_rx) = mpsc::unbounded_channel();
    let (inbound_tx, _inbound) = mpsc::channel(1);
    let mut channels = DriverChannels {
        outbound_rx,
        pending_cancel_rx,
        inbound_tx,
    };
    let mut dispatcher = RpcDispatcher::new();
    let (response_tx, mut response) = oneshot::channel();
    let cmd = Command::AsyncMessageToServerAck;
    assert!(dispatcher.register(Arc::new((0, cmd, "publish".into())), response_tx));
    let (connection, _) = blocked_test_connection();
    let driver = SocketDriver {
        framed: Framed::new(socket, TcpCodec::new()),
        generation: 0,
        cancel: CancellationToken::new(),
        shutdown: &connection.cancel,
        stop_reconnect: &connection.stop_reconnect,
        state: &connection.state,
        config: &config,
        channels: &mut channels,
        dispatcher: &mut dispatcher,
        is_producer: true,
    };

    // Start the heartbeat clock, then make all three sources ready
    // before polling again. Closing the queue bounds the test by frames
    // instead of CPU speed or the time taken by a load generator.
    tokio::time::pause();
    let mut run = Box::pin(driver.run());
    // Poll through the interval's immediate first tick, which the driver skips.
    tokio::select! {
        _ = &mut run => panic!("driver stopped before writes"),
        _ = tokio::time::sleep(Duration::from_millis(10)) => {}
    }
    peer.send(Package::new(Header::new(cmd, "publish")))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut writes = Vec::new();
    for _ in 0..CHANNEL_CAPACITY {
        let (command, completion) = queued_broadcast();
        outbound.try_send(command).unwrap();
        writes.push(completion);
    }
    drop(outbound);
    assert!(matches!(run.await, IoExitReason::AllSendersDropped));
    response.try_recv().expect("publish ACK starved").unwrap();
    while let Some(frame) = peer.next().await {
        if frame.unwrap().header.cmd == Command::HeartbeatRequest {
            return;
        }
    }
    panic!("heartbeat starved");
}

#[tokio::test]
async fn rejected_reply_warns_without_interrupting_consumer_deliveries() {
    use std::collections::HashMap;
    use tracing_subscriber::layer::{Context, SubscriberExt};

    struct Warnings(mpsc::UnboundedSender<HashMap<&'static str, String>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if event.metadata().level() == &tracing::Level::WARN {
                let mut fields = HashMap::new();
                event.record(
                    &mut |field: &tracing::field::Field, value: &dyn std::fmt::Debug| {
                        fields.insert(field.name(), format!("{value:?}"));
                    },
                );
                self.0.send(fields).unwrap();
            }
        }
    }

    let (tx, mut warnings) = mpsc::unbounded_channel();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(Warnings(tx)));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let config =
        TcpConfig::new(endpoint).with_reconnect(ReconnectPolicy::default().with_max_retries(0));
    let role = UserAgent::from_role(&config, "g", "sub").unwrap();
    let (connected, mut socket) = tokio::join!(
        TcpConnection::connect(config, role),
        accept_hello(&listener)
    );
    let (conn, inbound, _) = connected.unwrap();

    for (cmd, code) in [
        (Command::ResponseToClient, 1),
        (Command::ResponseToServer, 0),
        (Command::ResponseToServer, 1),
    ] {
        let mut header = Header::new(cmd, "reply-seq");
        header.code = code;
        header.desc = Some("Tps overload, global flow control".into());
        header.set_property("passwd", "private-password");
        socket
            .feed(Package::new(header).with_body(PackageBody::Text("private-body".into())))
            .await
            .unwrap();
    }
    socket
        .send(message::package(Command::RequestToClient))
        .await
        .unwrap();
    let next = tokio::time::timeout(Duration::from_secs(3), inbound.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.package.header.cmd, Command::RequestToClient);
    conn.mark_flushed(next.generation, next.position).await;
    conn.shutdown();
    conn.wait_for_shutdown().await.unwrap();

    let warning = warnings.try_recv().unwrap();
    assert_eq!(warning["seq"], r#""reply-seq""#);
    assert_eq!(warning["code"], "1");
    assert!(warning["desc"].contains("Tps overload"));
    assert!(warning["message"].contains("RESPONSE_TO_SERVER"));
    assert!(!warning.values().any(|value| value.contains("private-")));
    assert!(warnings.try_recv().is_err());
}

#[tokio::test]
async fn publisher_ignores_late_rejection_and_only_acks_orphan_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = Framed::new(stream, TcpCodec::new());
        let hello = socket.next().await.unwrap().unwrap();
        socket
            .send(Package::new(Header::new(
                Command::HelloResponse,
                hello.header.seq.unwrap(),
            )))
            .await
            .unwrap();
        let publish = socket.next().await.unwrap().unwrap();
        let mut rejection = Header::new(Command::ResponseToClient, "expired-request");
        rejection.code = 1;
        socket.send(Package::new(rejection)).await.unwrap();
        // A consumer delivery must never reach the publisher's handler.
        let wrong_role = message::build_message_package(
            EventMeshMessage::new("orders", "consumer only").unwrap(),
            Command::AsyncMessageToClient,
        )
        .unwrap();
        socket.send(wrong_role).await.unwrap();
        let push = message::build_message_package(
            EventMeshMessage::new("orders", "valid push").unwrap(),
            Command::ResponseToClient,
        )
        .unwrap();
        socket.send(push.clone()).await.unwrap();
        let ack = socket.next().await.unwrap().unwrap();
        assert_eq!(ack.header.cmd, Command::ResponseToClientAck);
        assert_eq!(ack.header.seq, push.header.seq);
        socket
            .send(Package::new(Header::new(
                Command::AsyncMessageToServerAck,
                publish.header.seq.unwrap(),
            )))
            .await
            .unwrap();
        socket
    });
    let (handled, mut deliveries) = mpsc::unbounded_channel();
    let producer = crate::tcp::TcpClient::new(
        TcpConfig::new(endpoint).with_reconnect(ReconnectPolicy::default().with_max_retries(0)),
    )
    .unwrap()
    .producer_with_handler("g", move |message: crate::Message| {
        handled
            .send(message.into_event_mesh().unwrap().content().to_owned())
            .unwrap();
        async { Ok(()) }
    })
    .await
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(3),
        producer.publish(EventMeshMessage::new("orders", "pending").unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    let _socket = server.await.unwrap();
    assert_eq!(deliveries.try_recv().unwrap(), "valid push");
    assert!(deliveries.try_recv().is_err());
    producer.shutdown();
    producer.join().await.unwrap();
}

#[tokio::test]
async fn role_keeps_a_completed_failure_if_shutdown_already_retired_the_only_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let config =
        TcpConfig::new(endpoint).with_reconnect(ReconnectPolicy::default().with_max_retries(0));
    let role = UserAgent::from_role(&config, "g", "pub").unwrap();
    let (connected, _socket) = tokio::join!(
        TcpConnection::connect(config, role),
        accept_hello(&listener)
    );
    let (conn, _inbound, _) = connected.unwrap();
    let generation = conn.state.lock().await.generation;
    let failure = DeliveryFailure::Processing(Error::handler("completed"));
    // Force the supervisor to finish before the receive task can hand
    // over its result. No subsequent socket can recover this delivery.
    conn.shutdown();
    conn.wait_for_shutdown().await.unwrap();
    assert!(matches!(
        conn.request_reconnect(generation, failure).await,
        Err(Error::Handler(_))
    ));
}

#[tokio::test]
async fn terminal_eof_preserves_completed_producer_operations() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let config =
        TcpConfig::new(endpoint).with_reconnect(ReconnectPolicy::default().with_max_retries(0));
    let client = crate::TcpClient::new(config).unwrap();
    let (producer, mut socket) = tokio::join!(
        client.producer_with_handler("orders", |_| async { Ok(()) }),
        accept_hello(&listener)
    );
    let producer = producer.unwrap();
    let msg = || EventMeshMessage::new("orders", "ping").unwrap();

    // Enqueue each operation, then let the supervisor and push task finish
    // before polling any caller again. No explicit shutdown is requested.
    let mut broadcast = std::pin::pin!(producer.broadcast(msg()));
    let mut publish = std::pin::pin!(producer.publish(msg()));
    let mut request = std::pin::pin!(producer.request_reply(msg()));
    assert!(futures_util::poll!(&mut broadcast).is_pending());
    assert!(futures_util::poll!(&mut publish).is_pending());
    assert!(futures_util::poll!(&mut request).is_pending());

    tokio::time::timeout(Duration::from_secs(3), async {
        let sent = socket.next().await.unwrap().unwrap();
        assert_eq!(sent.header.cmd, Command::BroadcastMessageToServer);
        let sent = socket.next().await.unwrap().unwrap();
        assert_eq!(sent.header.cmd, Command::AsyncMessageToServer);
        socket
            .send(Package::new(Header::new(
                Command::AsyncMessageToServerAck,
                sent.header.seq.unwrap(),
            )))
            .await
            .unwrap();

        let sent = socket.next().await.unwrap().unwrap();
        assert_eq!(sent.header.cmd, Command::RequestToServer);
        let mut reply = message::build_message_package(
            EventMeshMessage::new("orders", "pong").unwrap(),
            Command::ResponseToClient,
        )
        .unwrap();
        reply.header.seq = sent.header.seq.clone();
        socket.send(reply).await.unwrap();
        let ack = socket.next().await.unwrap().unwrap();
        assert_eq!(ack.header.cmd, Command::ResponseToClientAck);
        assert_eq!(ack.header.seq, sent.header.seq);
        drop(socket);

        assert!(matches!(
            producer.join().await,
            Err(Error::ChannelClosed(_))
        ));
        publish.await.expect("matched publish ACK");
        let reply = request
            .await
            .expect("matched reply")
            .into_event_mesh()
            .unwrap();
        assert_eq!(reply.content(), "pong");
        broadcast.await.expect("completed local write");
    })
    .await
    .expect("terminal EOF must finish the push task and outstanding operations");
}

#[tokio::test]
async fn explicit_shutdown_still_preempts_a_ready_response() {
    let (conn, mut outbound) = blocked_test_connection();
    let _occupied = outbound.recv().await.unwrap();
    let package = message::package(Command::AsyncMessageToServer);
    let mut pending = std::pin::pin!(conn.io(package, Duration::from_secs(5)));
    assert!(futures_util::poll!(&mut pending).is_pending());
    let OutboundCommand::Request { response_tx, .. } = outbound.recv().await.unwrap() else {
        panic!("expected a publish");
    };
    response_tx
        .send(Ok(message::package(Command::AsyncMessageToServerAck)))
        .unwrap();
    conn.shutdown();
    assert!(matches!(pending.await, Err(Error::ChannelClosed(_))));
}

#[tokio::test]
async fn join_stops_a_live_supervisor_after_a_receive_task_panic() {
    let (connection, _outbound) = blocked_test_connection();
    let stop = connection.cancel.clone();
    *connection.join.lock().await = BackgroundTask::new(tokio::spawn(async move {
        stop.cancelled().await;
        Ok(())
    }));
    let mut driver = BackgroundTask::new(tokio::spawn(async { panic!("receive task failed") }));
    let result = tokio::time::timeout(Duration::from_secs(1), connection.join_driver(&mut driver))
        .await
        .expect("a failed receive task must stop its supervisor");
    assert!(matches!(result, Err(Error::Tcp(_))));
}

#[tokio::test]
async fn retiring_a_push_during_teardown_preserves_a_matched_publish() {
    let (mut connection, mut outbound) = blocked_test_connection();
    Arc::get_mut(&mut connection).unwrap().reconnect_enabled = false;
    let _occupied = outbound.recv().await.unwrap();
    let package = message::package(Command::AsyncMessageToServer);
    let mut publish = std::pin::pin!(connection.io(package, Duration::from_secs(5)));
    assert!(futures_util::poll!(&mut publish).is_pending());
    let OutboundCommand::Request { response_tx, .. } = outbound.try_recv().unwrap() else {
        panic!("expected a publish");
    };
    response_tx
        .send(Ok(message::package(Command::AsyncMessageToServerAck)))
        .unwrap();

    // The supervisor has retired the socket but still owns outbound_rx.
    simulate_teardown(&connection, &mut outbound).await;
    let failure = DeliveryFailure::Processing(Error::handler("late push failure"));
    assert!(connection.request_reconnect(0, failure).await.is_err());
    connection.stop_io();
    assert!(!connection.outbound_tx.is_closed());
    assert_eq!(
        publish.await.unwrap().header.cmd,
        Command::AsyncMessageToServerAck
    );
}

#[tokio::test(start_paused = true)]
async fn terminal_close_wakes_a_serialized_publish_before_the_first_caller_resumes() {
    let (connection, mut outbound) = blocked_test_connection();
    connection.state.lock().await.publish_gate = Some(Arc::new(Semaphore::new(1)));
    let _occupied = outbound.recv().await.unwrap();
    let publish = || {
        connection.io(
            message::package(Command::AsyncMessageToServer),
            Duration::from_secs(5),
        )
    };
    let mut first = std::pin::pin!(publish());
    let mut queued = std::pin::pin!(publish());
    assert!(futures_util::poll!(&mut first).is_pending());
    assert!(futures_util::poll!(&mut queued).is_pending());
    let OutboundCommand::Request { response_tx, .. } = outbound.try_recv().unwrap() else {
        panic!("expected a publish");
    };
    response_tx
        .send(Ok(message::package(Command::AsyncMessageToServerAck)))
        .unwrap();
    // A supervisor panic can drop the receiver without retiring the socket.
    drop(outbound);

    assert!(matches!(queued.await, Err(Error::ChannelClosed(_))));
    first
        .await
        .expect("the first publish was already acknowledged");
}

#[tokio::test]
async fn producer_join_retains_terminal_push_failure() {
    assert_terminal_push_failure(false).await;
}

#[tokio::test]
async fn producer_shutdown_retains_terminal_push_failure() {
    assert_terminal_push_failure(true).await;
}

async fn assert_terminal_push_failure(shutdown: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let client = crate::TcpClient::new(
        TcpConfig::new(endpoint).with_reconnect(ReconnectPolicy::default().with_max_retries(0)),
    )
    .unwrap();
    let (failed, mut seen) = mpsc::unbounded_channel();
    let (producer, mut socket) = tokio::join!(
        client.producer_with_handler("g", move |_| {
            failed.send(()).unwrap();
            async { Err(Error::handler(std::io::Error::other("handler failed"))) }
        }),
        accept_hello(&listener)
    );
    let producer = producer.unwrap();

    // Wake the application on the same poll that fails the handler.
    // Shutdown may run before the supervisor observes socket cancellation.
    let app = tokio::spawn(async move {
        seen.recv().await.unwrap();
        if shutdown {
            producer.shutdown();
        }
        producer.join().await
    });
    tokio::task::yield_now().await;
    let push = message::build_message_package(
        EventMeshMessage::new("orders", "payload").unwrap(),
        Command::ResponseToClient,
    )
    .unwrap();
    socket.send(push).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), app)
        .await
        .expect("terminal failure must stop the producer")
        .unwrap();
    assert!(
        matches!(&result, Err(Error::Handler(source)) if source.is::<std::io::Error>()),
        "join returned {result:?}"
    );
}

async fn producer_with_blocked_push(
    listener: &TcpListener,
) -> (
    crate::tcp::TcpProducer,
    Framed<tokio::net::TcpStream, TcpCodec>,
    oneshot::Sender<()>,
) {
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let config = TcpConfig::new(endpoint).with_reconnect(
        ReconnectPolicy::default()
            .with_max_retries(1)
            .with_initial_backoff(Duration::from_millis(20)),
    );
    let client = crate::TcpClient::new(config).unwrap();
    let (started, mut received) = mpsc::unbounded_channel();
    let (producer, mut socket) = tokio::join!(
        client.producer_with_handler("g", move |_| {
            let (release, blocked) = oneshot::channel();
            started.send(release).unwrap();
            async move {
                blocked.await.unwrap();
                Ok(())
            }
        }),
        accept_hello(listener)
    );
    let push = message::build_message_package(
        EventMeshMessage::new("orders", "push").unwrap(),
        Command::ResponseToClient,
    )
    .unwrap();
    socket.send(push).await.unwrap();
    (producer.unwrap(), socket, received.recv().await.unwrap())
}

#[tokio::test]
async fn producer_shutdown_cancels_a_blocked_push_handler_without_ack() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        let (producer, mut socket, release) = producer_with_blocked_push(&listener).await;
        let joined = producer.join();
        tokio::pin!(joined);
        assert!(futures_util::poll!(&mut joined).is_pending());
        producer.shutdown();
        joined.await.unwrap();
        assert!(release.is_closed());
        while let Some(frame) = socket.next().await {
            assert_eq!(frame.unwrap().header.cmd, Command::ClientGoodbyeRequest);
        }
    })
    .await
    .expect("shutdown must interrupt a blocked publisher handler");
}

#[tokio::test]
async fn producer_redirect_cancels_a_blocked_push_handler_without_ack() {
    use crate::transport::tcp::frame::RedirectInfo;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        let (producer, mut socket, release) = producer_with_blocked_push(&listener).await;
        let redirect = message::package(Command::RedirectToClient).with_body(
            PackageBody::RedirectInfo(RedirectInfo {
                ip: "10.0.0.9".into(),
                port: 10000,
            }),
        );
        socket.send(redirect).await.unwrap();
        assert!(matches!(
            producer.join().await,
            Err(Error::TcpRedirect { ip, port: 10000 }) if ip == "10.0.0.9"
        ));
        assert!(release.is_closed());
        assert!(socket.next().await.is_none());
    })
    .await
    .expect("redirect must interrupt a blocked publisher handler");
}

#[tokio::test]
async fn producer_reconnect_exhaustion_cancels_a_blocked_push_handler() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        let (producer, socket, release) = producer_with_blocked_push(&listener).await;
        drop(socket);
        // Recover once, then fail the next HELLO to exhaust the new budget.
        drop(accept_hello(&listener).await);
        let mut retry = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
        let hello = retry.next().await.unwrap().unwrap();
        assert_eq!(hello.header.cmd, Command::HelloRequest);
        assert!(
            !release.is_closed(),
            "recovery must leave the handler running"
        );
        drop(retry);
        assert!(matches!(
            producer.join().await,
            Err(Error::TcpReconnect { attempts: 1, .. })
        ));
        assert!(release.is_closed());
    })
    .await
    .expect("exhausted retries must interrupt a blocked publisher handler");
}

/// A request/reply round-trip must produce a correlated `RESPONSE_TO_CLIENT_ACK`.
#[tokio::test]
async fn request_reply_acks_response_to_client() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let (ack_tx, ack_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut framed = Framed::new(stream, TcpCodec::new());

        // 1. HELLO handshake.
        let hello = framed.next().await.unwrap().unwrap();
        assert_eq!(hello.header.cmd, Command::HelloRequest);
        let hello_resp = Package::new(Header::new(Command::HelloResponse, "hello-seq"));
        framed.send(hello_resp).await.unwrap();

        // 2. Receive REQUEST_TO_SERVER; echo a RESPONSE_TO_CLIENT with the
        //    same seq + a JSON body (code 0 = success).
        let req = framed.next().await.unwrap().unwrap();
        assert_eq!(req.header.cmd, Command::RequestToServer);
        let seq = req.header.seq.clone().unwrap_or_default();
        // Late publish ACKs and unsolicited broadcast ACKs belong to no
        // push handler. Even a matching seq must not steal this reply.
        for i in 0..=CHANNEL_CAPACITY {
            let cmd = if i % 2 == 0 {
                Command::BroadcastMessageToServerAck
            } else {
                Command::AsyncMessageToServerAck
            };
            framed
                .feed(Package::new(Header::new(cmd, seq.clone())))
                .await
                .unwrap();
        }
        let body = PackageBody::Text(
            serde_json::json!({
                "topic": "reply",
                "body": "pong",
            })
            .to_string(),
        );
        let mut resp_hdr = Header::new(Command::ResponseToClient, seq.clone());
        resp_hdr.code = 0;
        resp_hdr.set_property("protocoltype", "eventmeshmessage");
        framed
            .send(Package {
                header: resp_hdr,
                body,
            })
            .await
            .unwrap();

        // 3. Expect the client to ACK with RESPONSE_TO_CLIENT_ACK carrying
        //    the same seq. Heartbeat frames may interleave, so scan until we
        //    see the ACK (heartbeat interval is large, so usually first).
        let mut got_ack = None;
        for _ in 0..8 {
            match framed.next().await {
                Some(Ok(pkg)) => {
                    if pkg.header.cmd == Command::ResponseToClientAck {
                        got_ack = Some(pkg.header.seq.clone().unwrap_or_default());
                        break;
                    }
                }
                _ => break,
            }
        }
        let _ = ack_tx.send(got_ack);

        while let Some(frame) = framed.next().await {
            assert_eq!(frame.unwrap().header.cmd, Command::ClientGoodbyeRequest);
        }
    });

    let config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
        .with_control_timeout(Duration::from_secs(3))
        .with_heartbeat_interval(Duration::from_secs(60))
        .with_reconnect(ReconnectPolicy::default().with_max_retries(0));

    let producer = crate::TcpClient::new(config)
        .unwrap()
        .producer("g")
        .await
        .expect("connect");

    let msg = EventMeshMessage::new("t", "ping").unwrap();
    let reply = producer
        .request_reply_with_timeout(msg, Duration::from_secs(3))
        .await
        .expect("request_reply");
    let reply = reply.into_event_mesh().expect("native reply");
    assert_eq!(reply.topic(), "reply");
    assert_eq!(reply.content(), "pong");

    producer.shutdown();
    producer.join().await.unwrap();

    let ack_seq = ack_rx
        .await
        .expect("server did not observe any frames after the reply")
        .expect("no RESPONSE_TO_CLIENT_ACK received by the server");
    // The ACK must echo the RR correlation seq.
    assert!(
        !ack_seq.is_empty(),
        "RESPONSE_TO_CLIENT_ACK must carry the reply seq"
    );

    server.await.unwrap();
}

async fn accept_hello(listener: &TcpListener) -> Framed<tokio::net::TcpStream, TcpCodec> {
    let mut socket = Framed::new(listener.accept().await.unwrap().0, TcpCodec::new());
    let hello = socket.next().await.unwrap().unwrap();
    assert_eq!(hello.header.cmd, Command::HelloRequest);
    socket
        .send(Package::new(Header::new(
            Command::HelloResponse,
            hello.header.seq.unwrap(),
        )))
        .await
        .unwrap();
    socket
}

#[tokio::test]
async fn producer_join_preserves_frame_errors_after_hello() {
    use tokio::io::AsyncWriteExt;

    async fn join_after(frame: &[u8]) -> Error {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = TcpConfig::new(Endpoint::new("127.0.0.1", addr.port()).unwrap())
            .with_reconnect(ReconnectPolicy::default().with_max_retries(0));
        let client = crate::TcpClient::new(config).unwrap();
        let (producer, mut peer) = tokio::join!(client.producer("g"), accept_hello(&listener));
        peer.get_mut().write_all(frame).await.unwrap();
        peer.get_mut().shutdown().await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), producer.unwrap().join())
            .await
            .expect("a bad frame must stop the connection")
            .unwrap_err()
    }

    // A complete frame with a one-byte, invalid JSON header.
    let frame = b"EventMesh0000\0\0\0\x0e\0\0\0\x01{";
    assert!(matches!(join_after(frame).await, Error::Codec(error) if error.is_eof()));
    // EOF before the header is an I/O failure from the framed stream.
    let truncated = &frame[..frame.len() - 1];
    assert!(matches!(join_after(truncated).await, Error::Io(_)));
}

#[tokio::test]
async fn producer_hello_restores_the_retry_budget_after_each_close() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let config = TcpConfig::new(endpoint).with_reconnect(
        ReconnectPolicy::default()
            .with_max_retries(1)
            .with_initial_backoff(Duration::from_millis(20)),
    );
    let user_agent = UserAgent::from_role(&config, "g", "pub").unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        let (conn, mut socket) = tokio::join!(
            TcpConnection::connect(config, user_agent),
            accept_hello(&listener)
        );
        let (conn, _, mut reconnect_rx) = conn.unwrap();
        for generation in 1..=2 {
            drop(socket);
            socket = accept_hello(&listener).await;
            reconnect_rx.changed().await.unwrap();
            assert_eq!(*reconnect_rx.borrow_and_update(), generation);
            assert!(conn.is_generation_active(generation).await);
        }
        conn.shutdown();
        conn.wait_for_shutdown().await.unwrap();
    })
    .await
    .expect("each successful HELLO must allow a fresh producer recovery");
}

#[tokio::test]
async fn publish_ack_cannot_confirm_another_native_event() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let client = crate::TcpClient::new(TcpConfig::new(endpoint)).unwrap();
    let (producer, mut socket) = tokio::join!(client.producer("g"), accept_hello(&listener));
    let producer = producer.unwrap();
    let publish = || {
        producer.publish(
            EventMeshMessage::new("orders", "created")
                .unwrap()
                .with_unique_id("business-id"),
        )
    };
    for code in [0, 1] {
        let server = async {
            let first = socket.next().await.unwrap().unwrap();
            let second = socket.next().await.unwrap().unwrap();
            // Runtime can use the second frame's sequence in the first
            // publish callback, while the echoed event keeps the first ID.
            let body = serde_json::json!({"id": first.header.seq, "specVersion": "V1"});
            for request in [second, first] {
                let mut ack = Header::new(
                    Command::AsyncMessageToServerAck,
                    request.header.seq.unwrap(),
                );
                ack.code = code;
                socket
                    .send(Package::new(ack).with_body(PackageBody::Text(body.to_string())))
                    .await
                    .unwrap();
            }
        };
        let (first, second, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(biased; publish(), publish(), server)
        })
        .await
        .unwrap();
        if code == 0 {
            first.unwrap();
        } else {
            assert!(matches!(first, Err(Error::Server { code: 1, .. })));
        }
        assert!(matches!(
            second,
            Err(Error::Protocol {
                transport: "tcp",
                ..
            })
        ));
    }
    producer.shutdown();
    producer.join().await.unwrap();
}

#[cfg(feature = "cloud_events")]
#[tokio::test]
async fn publish_ack_checks_cloud_event_source_and_id_before_status() {
    use cloudevents::{EventBuilder, EventBuilderV10};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let client = crate::TcpClient::new(TcpConfig::new(endpoint)).unwrap();
    let (producer, mut socket) = tokio::join!(client.producer("g"), accept_hello(&listener));
    let producer = producer.unwrap();
    let event = EventBuilderV10::new()
        .id("ce-id")
        .source("/orders")
        .ty("created")
        .subject("orders")
        .data(
            "application/cloudevents+json",
            serde_json::json!({"order":42}),
        )
        .build()
        .unwrap();
    for (echo, mismatch) in [
        (r#"{"id":"ce-id","source":"/orders"}"#, false),
        (r#"{"id":"ce-id","source":"/billing"}"#, true),
        (r#"{"id":"other-id","source":"/orders"}"#, true),
        (
            r#"{"id":"other-id","source":"/orders","source":"/orders"}"#,
            true,
        ),
        (r#"{"id":"other-id","id":"ce-id","source":"/orders"}"#, true),
        (r#"{"id":"ce-id"}"#, false),
        (r#"{"id":"other-id"}"#, true),
        (r#"{"source":"/billing"}"#, true),
        (r#"{"id":null,"source":"/billing"}"#, true),
        (r#"{"id":"other-id","source":123}"#, true),
        (r#"{"id":"  ","source":""}"#, false),
        ("OK", false),
    ] {
        for code in [0, 1] {
            let server = async {
                let request = socket.next().await.unwrap().unwrap();
                let mut ack = Header::new(
                    Command::AsyncMessageToServerAck,
                    request.header.seq.unwrap(),
                );
                ack.code = code;
                socket
                    .send(Package::new(ack).with_body(PackageBody::Text(echo.into())))
                    .await
                    .unwrap();
            };
            let (receipt, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(producer.publish(event.clone()), server)
            })
            .await
            .unwrap();
            if mismatch {
                assert!(
                    matches!(
                        receipt,
                        Err(Error::Protocol {
                            transport: "tcp",
                            ..
                        })
                    ),
                    "{echo} (code {code})"
                );
            } else if code == 0 {
                receipt.unwrap();
            } else {
                assert!(
                    matches!(receipt, Err(Error::Server { code: 1, .. })),
                    "{echo}"
                );
            }
        }
    }
    producer.shutdown();
    producer.join().await.unwrap();
}

#[tokio::test]
async fn serialized_publish_only_delays_other_publishes_on_the_same_producer() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let default = TcpConfig::new(endpoint);
    let publish = Command::AsyncMessageToServer;
    let broadcast = Command::BroadcastMessageToServer;
    for (config, expected) in [
        (default.clone(), [publish, publish, broadcast]),
        (
            default.with_serialized_publish(true),
            [publish, broadcast, publish],
        ),
    ] {
        let client = crate::tcp::TcpClient::new(config).unwrap();
        let (producer, mut socket) = tokio::join!(client.producer("g"), accept_hello(&listener));
        let producer = producer.unwrap();
        let message = || EventMeshMessage::new("orders", "created").unwrap();
        let server = async {
            let first = socket.next().await.unwrap().unwrap();
            let next = socket.next().await.unwrap().unwrap();
            let ack = |pkg| message::echo_response(Command::AsyncMessageToServerAck, pkg);
            let first_cmd = first.header.cmd;
            socket.send(ack(first)).await.unwrap();
            let last = socket.next().await.unwrap().unwrap();
            assert_eq!([first_cmd, next.header.cmd, last.header.cmd], expected);
            let second = if next.header.cmd == publish {
                next
            } else {
                last
            };
            socket.send(ack(second)).await.unwrap();
        };
        // Poll in a fixed order. Only the serialized producer should
        // let the broadcast pass the second publish before the first ACK.
        let (first, second, sent, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(biased;
                producer.publish(message()),
                producer.publish(message()),
                producer.broadcast(message()),
                server,
            )
        })
        .await
        .unwrap();
        first.unwrap();
        second.unwrap();
        sent.unwrap();
        producer.shutdown();
        producer.join().await.unwrap();
    }
}

#[tokio::test]
async fn serialized_publish_is_scoped_to_the_socket_generation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let config = TcpConfig::new(endpoint)
        .with_serialized_publish(true)
        .with_reconnect(
            ReconnectPolicy::default()
                .with_max_retries(1)
                .with_initial_backoff(Duration::from_millis(10)),
        );
    let user_agent = UserAgent::from_role(&config, "g", "pub").unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        let (conn, mut socket) = tokio::join!(
            TcpConnection::connect(config, user_agent),
            accept_hello(&listener)
        );
        let (conn, _, mut reconnect_rx) = conn.unwrap();
        let timeout = Duration::from_secs(5);
        let publish = || conn.io(message::package(Command::AsyncMessageToServer), timeout);
        let mut first = std::pin::pin!(publish());
        let mut queued = std::pin::pin!(publish());
        let mut suspended = std::pin::pin!(publish());
        assert!(futures_util::poll!(&mut first).is_pending());
        assert!(futures_util::poll!(&mut queued).is_pending());
        assert!(futures_util::poll!(&mut suspended).is_pending());
        let sent = socket.next().await.unwrap().unwrap();
        let first_seq = sent.header.seq.clone();
        socket
            .send(message::echo_response(
                Command::AsyncMessageToServerAck,
                sent,
            ))
            .await
            .unwrap();
        drop(socket);

        // The old queue must wake before the peer answers another HELLO.
        assert!(matches!(queued.await, Err(Error::ChannelClosed(_))));
        let mut replacement = accept_hello(&listener).await;
        reconnect_rx.changed().await.unwrap();
        assert_eq!(*reconnect_rx.borrow_and_update(), 1);

        // Neither the old permit holder nor the remaining waiter is polled.
        let fresh = message::package(Command::AsyncMessageToServer);
        let seq = fresh.header.seq.clone();
        let (result, ()) = tokio::join!(conn.io(fresh, timeout), async {
            let sent = replacement.next().await.unwrap().unwrap();
            assert_eq!(sent.header.seq, seq);
            replacement
                .send(message::echo_response(
                    Command::AsyncMessageToServerAck,
                    sent,
                ))
                .await
                .unwrap();
        });
        assert_eq!(result.unwrap().header.seq, seq);
        assert!(matches!(suspended.await, Err(Error::ChannelClosed(_))));
        assert_eq!(first.await.unwrap().header.seq, first_seq);
        conn.shutdown();
        conn.wait_for_shutdown().await.unwrap();
    })
    .await
    .expect("a replacement socket must publish independently of earlier callers");
}

#[tokio::test(start_paused = true)]
async fn serialized_publish_uses_one_deadline_for_lock_and_ack() {
    let (conn, mut outbound) = blocked_test_connection();
    let gate = Arc::new(Semaphore::new(1));
    conn.state.lock().await.publish_gate = Some(gate.clone());
    let _occupied = outbound.recv().await.unwrap();
    let lock = gate.acquire().await.unwrap();
    let timeout = Duration::from_millis(100);
    let expired = conn
        .io(message::package(Command::AsyncMessageToServer), timeout)
        .await;
    assert!(matches!(expired, Err(Error::Timeout(value)) if value == timeout));
    assert!(outbound.is_empty());

    let publish = conn.io(message::package(Command::AsyncMessageToServer), timeout);
    tokio::pin!(publish);
    assert!(futures_util::poll!(&mut publish).is_pending());
    assert!(outbound.is_empty());
    tokio::time::advance(Duration::from_millis(60)).await;
    drop(lock);
    assert!(futures_util::poll!(&mut publish).is_pending());
    let _waiting_for_ack = outbound.try_recv().unwrap();
    let result = tokio::time::timeout(Duration::from_millis(45), publish)
        .await
        .expect("waiting for the publish lock must consume the request timeout");
    assert!(matches!(result, Err(Error::Timeout(value)) if value == timeout));
}

#[tokio::test]
async fn shutdown_flushes_one_goodbye_without_waiting_for_a_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap();
    let config = TcpConfig::new(endpoint);
    let user_agent = UserAgent::from_role(&config, "g", "pub").unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        let (conn, mut socket) = tokio::join!(
            TcpConnection::connect(config, user_agent),
            accept_hello(&listener)
        );
        let (conn, _, _) = conn.unwrap();
        conn.shutdown();
        conn.shutdown();
        conn.wait_for_shutdown().await.unwrap();
        let goodbye = socket.next().await.unwrap().unwrap();
        assert_eq!(goodbye.header.cmd, Command::ClientGoodbyeRequest);
        assert!(socket.next().await.is_none());
    })
    .await
    .expect("shutdown must not wait for a GOODBYE response");
}
