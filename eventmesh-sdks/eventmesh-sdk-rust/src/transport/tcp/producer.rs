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

//! TCP producer.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tracing::warn;

use crate::config::TcpConfig;
use crate::error::{Error, Result};
use crate::handler::Handlers;
use crate::message::{Message, PublishReceipt};
use crate::transport::task::BackgroundTask;
use crate::transport::tcp::connection::{DeliveryFailure, InboundQueue, TcpConnection};
use crate::transport::tcp::delivery::dispatch;
use crate::transport::tcp::frame::{Command, UserAgent};
use crate::transport::tcp::message;
use crate::NotificationHandler;

/// TCP-based producer.
///
/// Created via [`crate::tcp::TcpClient::producer`], which opens a TCP connection, performs
/// the HELLO handshake (role = pub), and starts the background heartbeat.
///
/// Publishing, broadcasting, and sending a request check both the optional
/// [`TcpConfig::with_max_event_size`] content limit and the 4 MiB frame limit
/// before queueing. Exceeding either returns [`Error::InvalidArgument`]
/// without interrupting other requests or closing the socket.
/// Native messages omit blank sequence numbers and unique IDs from the
/// wire header and body.
///
/// A producer handler receives unmatched responses as notifications. A
/// successful notification sends an ACK without sending another reply.
/// The handler may continue across reconnects. Shutdown or a terminal
/// connection failure cancels an in-flight handler without an ACK.
#[must_use = "dropping the producer closes its TCP connection"]
pub struct TcpProducer {
    conn: Arc<TcpConnection>,
    request_timeout: Duration,
    responses: Option<Mutex<BackgroundTask<Result<()>>>>,
}

impl TcpProducer {
    /// Connect to the EventMesh TCP endpoint and perform the HELLO handshake.
    ///
    /// The reconnect policy from the config controls automatic reconnection
    /// after I/O failures (enabled by default).
    pub(crate) async fn connect(
        config: TcpConfig,
        group: impl Into<String>,
        handler: Option<impl NotificationHandler>,
    ) -> Result<Self> {
        let group = group.into();
        crate::config::validate_group("producer", &group)?;
        let user_agent = UserAgent::from_role(&config, group, "pub")?;
        let request_timeout = config.request_timeout();
        let (conn, inbound, _) = TcpConnection::connect(config, user_agent).await?;
        let responses = handler
            .map(|handler| Mutex::new(spawn_response_driver(conn.clone(), inbound, handler)));
        Ok(Self {
            conn,
            request_timeout,
            responses,
        })
    }

    /// Publish one message and wait for the server acknowledgement.
    ///
    /// [`TcpConfig::with_serialized_publish`] can limit this producer to one
    /// outstanding publish. Waiting for a turn counts against the request
    /// timeout. For both success and failure ACKs, the SDK checks the
    /// echoed event ID against the native frame sequence or the CloudEvent's
    /// ID. It also checks a CloudEvent's source when present. ACKs without
    /// these fields rely on the frame sequence alone. Mismatched or duplicate
    /// identity fields return [`Error::Protocol`]. In either case, or on a
    /// timeout after sending, the outcome is uncertain. The SDK never retries automatically.
    ///
    /// To match the Java TCP examples, set `msgtype` to `persistent` as a
    /// native property or CloudEvent extension. A forwarded CloudEvent keeps
    /// this extension. A forwarded native message requires an explicit value.
    ///
    /// CloudEvents require a valid URI reference as the source, a nonblank
    /// subject, JSON data and `datacontenttype = application/cloudevents+json`.
    /// Text and byte payloads must contain a complete JSON document. Use
    /// `serde_json::json!("created")` for a JSON string value. Integer
    /// extensions must fit in `i32`. Use decimal strings for wider values.
    /// Invalid payloads and out-of-range integers return [`Error::InvalidMessage`].
    pub async fn publish(&self, message: impl Into<Message>) -> Result<PublishReceipt> {
        let message = message.into();
        let expected = message::PublishIdentity::from(&message);
        let package = message::encode_outbound(
            message,
            Command::AsyncMessageToServer,
            self.conn.max_event_size(),
        )?;
        let response = self.conn.io(package, self.request_timeout).await?;
        expected.check_ack(&response)?;
        PublishReceipt::from_response(
            message::response_from_pkg(&response),
            "TCP operation failed",
        )
    }

    /// Broadcast a message, waiting for its local socket write without a server ACK.
    ///
    /// Queueing and writing share the TCP control timeout. A write failure or
    /// timeout does not establish whether the server received the message.
    /// CloudEvents have the same requirements as [`Self::publish`].
    pub async fn broadcast(&self, message: impl Into<Message>) -> Result<()> {
        let package = message::encode_outbound(
            message.into(),
            Command::BroadcastMessageToServer,
            self.conn.max_event_size(),
        )?;
        self.conn.send_and_flush(package).await
    }

    /// Send a message and await its reply using the configured request timeout.
    ///
    /// The SDK waits locally for up to 20 seconds by default. Runtime 1.12.0
    /// uses the message's `ttl` in milliseconds for the broker request and
    /// defaults to 3 seconds when it is absent. Set this independently with
    /// [`crate::EventMeshMessage::with_ttl_millis`] or a CloudEvent `ttl` extension.
    ///
    /// The returned variant follows the reply's wire protocol, independently
    /// of the request variant. CloudEvents have the same requirements as
    /// [`Self::publish`] with one exception. An integer `ttl` can use the
    /// full `i64` range because the SDK encodes it as a decimal string for
    /// Java Runtime requests. A boolean or a string that cannot be parsed
    /// as an `i64` millisecond count returns [`Error::InvalidMessage`].
    ///
    /// The driver attempts to acknowledge a matched response before handing
    /// it to the caller. An ACK write failure closes that socket. The caller
    /// can still receive the response within its original deadline.
    ///
    /// A reply with an absent or unknown `protocoltype` returns [`Error::Protocol`].
    /// Receiving a CloudEvent without `cloud_events` returns [`Error::Unsupported`].
    /// [`Error::Codec`] retains the original JSON error. An unexpected body or
    /// invalid native field returns [`Error::InvalidMessage`].
    pub async fn request_reply(&self, message: impl Into<Message>) -> Result<Message> {
        self.request_reply_with_timeout(message, self.request_timeout)
            .await
    }

    /// Send a message and await its reply within a per-operation timeout.
    ///
    /// This overrides only the local wait. The broker request still uses
    /// the message TTL as described in [`Self::request_reply`].
    ///
    /// The reply preserves its wire dialect and payload without converting
    /// between native messages and CloudEvents. A zero timeout is rejected.
    /// CloudEvent requirements are the same as for [`Self::request_reply`].
    pub async fn request_reply_with_timeout(
        &self,
        message: impl Into<Message>,
        timeout: Duration,
    ) -> Result<Message> {
        if timeout.is_zero() {
            return Err(Error::InvalidArgument(
                "request/reply timeout must be greater than zero".into(),
            ));
        }
        let package = message::encode_outbound(
            message.into(),
            Command::RequestToServer,
            self.conn.max_event_size(),
        )?;
        let response = self.conn.io(package, timeout).await?;
        message::decode_message(&response)
    }

    /// Signal the connection to stop and cancel any in-flight push handler.
    /// Await [`Self::join`] to finish shutdown and observe terminal errors,
    /// including a completed handler's failure when reconnect is disabled.
    /// An idle socket gets up to 100 ms or the control timeout, whichever
    /// is shorter, to flush GOODBYE. Shutdown does not wait for a response.
    pub fn shutdown(&self) {
        self.conn.shutdown();
    }

    /// Wait for the connection and optional push handler to stop.
    ///
    /// Only the first completed `join()` receives the terminal result. Other
    /// concurrent or later calls return `Ok(())` even if the producer failed.
    /// Cancelling this wait preserves any pending failures for the next `join()`.
    ///
    /// A server redirect ends the session and reports the target in [`Error::TcpRedirect`].
    /// If reconnect attempts fail during connection or HELLO, [`Error::TcpReconnect`]
    /// preserves the last error unless a delivery or heartbeat failure takes precedence.
    /// If an established socket fails with no retries left, this returns the original
    /// I/O, frame decoding or write timeout error under the same precedence rule.
    /// If a pushed response cannot be decoded and reconnect is disabled or
    /// exhausted, this returns the original decoding error. Application
    /// failures wrapped with [`Error::handler`] also retain their source.
    /// A rejected heartbeat or two consecutive missing heartbeat responses
    /// trigger recovery. If recovery is disabled or exhausted, this returns
    /// [`Error::Server`] or [`Error::Timeout`] respectively.
    pub async fn join(&self) -> Result<()> {
        match &self.responses {
            Some(driver) => self.conn.join_driver(&mut *driver.lock().await).await,
            None => self.conn.wait_for_shutdown().await,
        }
    }
}

fn spawn_response_driver(
    connection: Arc<TcpConnection>,
    inbound: Arc<InboundQueue>,
    handler: impl NotificationHandler,
) -> BackgroundTask<Result<()>> {
    let handlers = Handlers::notifications(handler);
    BackgroundTask::new(tokio::spawn(async move {
        let result = loop {
            let delivery = tokio::select! {
                biased;
                _ = connection.cancelled() => break Ok(()),
                delivery = inbound.recv() => match delivery {
                    Some(delivery) => delivery,
                    None => break Ok(()),
                },
            };
            let generation = delivery.generation;
            let handled = tokio::select! {
                biased;
                _ = connection.cancelled() => break Ok(()),
                result = dispatch(delivery, &connection, &handlers, Command::ResponseToClientAck) => result,
            };
            if let Err(error) = handled {
                if let DeliveryFailure::Permanent(error) = error {
                    if connection.is_generation_active(generation).await {
                        break Err(error);
                    }
                    continue;
                }
                warn!(%error, "publisher push delivery failed without ACK");
                if let Err(error) = connection.request_reconnect(generation, error).await {
                    break Err(error);
                }
            }
        };
        connection.shutdown();
        result
    }))
}
