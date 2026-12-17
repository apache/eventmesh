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

//! Native TCP client API.
//!
//! TCP delivery ACKs carry the ACK command and the incoming frame's exact
//! sequence. The Java SDK 1.12 echoes the payload, while Rust sends an empty
//! body and no delivery properties. Runtime correlates ACKs by session and
//! sequence. A request handler's business reply travels in a separate frame.

use crate::config::TcpConfig;
use crate::error::Result;
use crate::handler::{Handlers, NoHandler};
use crate::{NotificationHandler, RequestHandler};

pub use crate::transport::tcp::{TcpConsumer, TcpProducer};

/// A configured EventMesh TCP client.
///
/// Each role requires a nonblank group name. An empty or whitespace-only
/// group returns [`crate::Error::Config`] before the connection opens.
///
/// A redirect during HELLO or the consumer's initial LISTEN returns
/// [`crate::Error::TcpRedirect`] from the role factory. Later redirects end
/// the session and surface through the role's `join()`. The SDK does not
/// follow the advertised target.
#[derive(Clone)]
pub struct TcpClient {
    config: TcpConfig,
}

impl TcpClient {
    /// Validate a TCP client configuration. Role factories open connections.
    pub fn new(config: TcpConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Connect a producer role to the TCP endpoint.
    pub async fn producer(&self, group: impl Into<String>) -> Result<TcpProducer> {
        TcpProducer::connect(self.config.clone(), group, None::<NoHandler>).await
    }

    /// Connect a producer that handles unmatched server response pushes.
    ///
    /// Normal request/reply responses remain owned by their originating futures.
    /// This corresponds to Java TCP's `registerPubBusiHandler`.
    pub async fn producer_with_handler(
        &self,
        group: impl Into<String>,
        notifications: impl NotificationHandler,
    ) -> Result<TcpProducer> {
        TcpProducer::connect(self.config.clone(), group, Some(notifications)).await
    }

    /// Connect a consumer for asynchronous deliveries and broadcasts.
    pub async fn consumer(
        &self,
        group: impl Into<String>,
        notifications: impl NotificationHandler,
    ) -> Result<TcpConsumer> {
        TcpConsumer::connect(
            self.config.clone(),
            group,
            Handlers::notifications(notifications),
        )
        .await
    }

    /// Connect a consumer for [`crate::DeliveryType::Sync`] subscriptions.
    /// A successful handler must return a reply, which is sent before the ACK.
    /// A reply that cannot be encoded stops the consumer without sending either
    /// frame. [`TcpConsumer::join`] returns the original error, including
    /// [`crate::Error::InvalidMessage`] for an empty native reply and
    /// [`crate::Error::InvalidArgument`] for a reply exceeding
    /// [`TcpConfig::with_max_event_size`] or the 4 MiB frame limit.
    pub async fn request_consumer(
        &self,
        group: impl Into<String>,
        requests: impl RequestHandler,
    ) -> Result<TcpConsumer> {
        TcpConsumer::connect(self.config.clone(), group, Handlers::requests(requests)).await
    }

    /// Connect a consumer for both notifications and synchronous requests.
    ///
    /// The incoming TCP command selects the handler. Only `REQUEST_TO_CLIENT`
    /// calls the request handler, even if other consumers in the group
    /// registered the topic with different settings. The same reply limit
    /// and failure behavior as [`Self::request_consumer`] apply.
    pub async fn consumer_with_requests(
        &self,
        group: impl Into<String>,
        notifications: impl NotificationHandler,
        requests: impl RequestHandler,
    ) -> Result<TcpConsumer> {
        TcpConsumer::connect(
            self.config.clone(),
            group,
            Handlers::both(notifications, requests),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::{Endpoint, TcpConfig};
    use crate::transport::tcp::codec::TcpCodec;
    use crate::transport::tcp::frame::{Command, Header, Package, PackageBody};
    use crate::transport::tcp::message::decode_message;
    use crate::{Error, Message};
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, oneshot};
    use tokio_util::codec::Framed;

    struct ResponseHandler(mpsc::UnboundedSender<Message>);

    impl NotificationHandler for ResponseHandler {
        async fn notify(&self, message: Message) -> Result<()> {
            let _ = self.0.send(message);
            Ok(())
        }
    }

    #[test]
    fn tcp_rejects_process_ids_that_cannot_be_encoded_in_hello() {
        let config = TcpConfig::new(Endpoint::new("127.0.0.1", 10_000).unwrap());
        for pid in ["", "worker-42", "2147483648", "-2147483649"] {
            let identity = crate::config::Identity::default().with_process_id(pid);
            assert!(
                matches!(
                    TcpClient::new(config.clone().with_identity(identity)),
                    Err(Error::Config(message)) if message.contains("process ID")
                ),
                "{pid:?}"
            );
        }
    }

    #[tokio::test]
    async fn tcp_roles_validate_the_group_before_connecting() {
        let endpoint = Endpoint::new("127.0.0.1", 1).unwrap();
        let client = TcpClient::new(TcpConfig::new(endpoint)).unwrap();
        assert!(matches!(
            client.producer(String::new()).await,
            Err(Error::Config(reason)) if reason.contains("producer group")
        ));
        assert!(matches!(
            client.consumer("  ", |_: Message| async { Ok(()) }).await,
            Err(Error::Config(reason)) if reason.contains("consumer group")
        ));
    }

    #[tokio::test]
    async fn publishing_operations_reject_invalid_payloads_before_sending() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());
            let hello = framed.next().await.unwrap().unwrap();
            assert_eq!(hello.header.cmd, Command::HelloRequest);
            framed
                .send(Package::new(Header::new(
                    Command::HelloResponse,
                    hello.header.seq.unwrap(),
                )))
                .await
                .unwrap();
            while let Some(frame) = framed.next().await {
                assert_eq!(
                    frame.unwrap().header.cmd,
                    Command::ClientGoodbyeRequest,
                    "invalid publishes, broadcasts, and requests must not reach the socket"
                );
            }
        });
        let producer = TcpClient::new(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap()).with_max_event_size(3),
        )
        .unwrap()
        .producer("validation-test")
        .await
        .unwrap();
        for message in [
            crate::EventMeshMessage::new("orders", "").unwrap(),
            crate::EventMeshMessage::new("orders", "payload")
                .unwrap()
                .with_ttl_millis(0),
            crate::EventMeshMessage::new("orders", "payload")
                .unwrap()
                .with_ttl_millis(-1),
        ] {
            assert!(matches!(
                producer.publish(message.clone()).await,
                Err(Error::InvalidMessage(_))
            ));
            assert!(matches!(
                producer.broadcast(message.clone()).await,
                Err(Error::InvalidMessage(_))
            ));
            assert!(matches!(
                producer.request_reply(message).await,
                Err(Error::InvalidMessage(_))
            ));
        }
        let oversized = || crate::EventMeshMessage::new("orders", "小🦀!").unwrap();
        for result in [
            producer.publish(oversized()).await.map(|_| ()),
            producer.broadcast(oversized()).await,
            producer.request_reply(oversized()).await.map(|_| ()),
        ] {
            assert!(matches!(result, Err(Error::InvalidArgument(reason))
                if reason.contains("maxEventSize")));
        }
        producer.shutdown();
        producer.join().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn oversized_handler_reply_stops_the_consumer_without_reply_or_ack() {
        let reply = crate::EventMeshMessage::new("orders", "a".repeat(1001)).unwrap();
        let error = rejected_reply(reply.into(), Some(1000)).await;
        assert!(matches!(error, Error::InvalidArgument(reason) if reason.contains("maxEventSize")));
    }

    #[tokio::test]
    async fn reply_failing_the_frame_limit_stops_the_consumer_without_reply_or_ack() {
        // The body fits in 4 MiB, but the complete frame does not.
        let reply =
            crate::EventMeshMessage::new("orders", "x".repeat(4 * 1024 * 1024 - 1)).unwrap();
        let error = rejected_reply(reply.into(), None).await;
        assert!(matches!(error, Error::InvalidArgument(reason) if reason.contains("4194304")));
    }

    #[tokio::test]
    async fn empty_native_reply_stops_the_consumer_without_reply_or_ack() {
        let reply = crate::EventMeshMessage::new("orders", "").unwrap();
        let error = rejected_reply(reply.into(), None).await;
        assert!(matches!(error, Error::InvalidMessage(reason) if reason.contains("empty")));
    }

    #[tokio::test]
    async fn invalid_native_property_stops_the_consumer_without_reply_or_ack() {
        let reply = crate::EventMeshMessage::new("orders", "reply")
            .unwrap()
            .with_property("Bad-Key", "value")
            .unwrap();
        let error = rejected_reply(reply.into(), None).await;
        assert!(matches!(error, Error::InvalidMessage(reason) if reason.contains("Bad-Key")));
    }

    #[cfg(feature = "cloud_events")]
    #[tokio::test]
    async fn invalid_cloud_event_source_stops_the_consumer_without_reply_or_ack() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let reply = EventBuilderV10::new()
            .id("reply")
            .source("bad uri")
            .ty("response")
            .subject("orders")
            .data("application/cloudevents+json", serde_json::json!("ok"))
            .build()
            .unwrap();
        let error = rejected_reply(Message::CloudEvent(reply), None).await;
        assert!(matches!(error, Error::InvalidMessage(reason) if reason.contains("source")));
    }

    // Keep default (unlimited) reconnect enabled. A permanent error must
    // reach join() without waiting for another connection.
    async fn rejected_reply(reply: Message, limit: Option<usize>) -> Error {
        use crate::transport::tcp::message;
        use crate::{DeliveryType, EventMeshMessage, Subscription};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());
            for (request, response) in [
                (Command::HelloRequest, Command::HelloResponse),
                (Command::ListenRequest, Command::ListenResponse),
                (Command::SubscribeRequest, Command::SubscribeResponse),
            ] {
                let frame = framed.next().await.unwrap().unwrap();
                assert_eq!(frame.header.cmd, request);
                framed
                    .send(Package::new(Header::new(
                        response,
                        frame.header.seq.unwrap(),
                    )))
                    .await
                    .unwrap();
            }
            let request = message::build_message_package(
                EventMeshMessage::new("orders", "ping").unwrap(),
                Command::RequestToClient,
            )
            .unwrap();
            framed.send(request).await.unwrap();
            while let Some(frame) = framed.next().await {
                assert_eq!(frame.unwrap().header.cmd, Command::ClientGoodbyeRequest);
            }
        });
        let mut config = TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap());
        if let Some(limit) = limit {
            config = config.with_max_event_size(limit);
        }
        let consumer = TcpClient::new(config)
            .unwrap()
            .request_consumer("invalid-reply", move |_: Message| {
                std::future::ready(Ok(reply.clone()))
            })
            .await
            .unwrap();
        consumer
            .subscribe(Subscription::new("orders").with_delivery_type(DeliveryType::Sync))
            .await
            .unwrap();
        let error = tokio::time::timeout(Duration::from_secs(3), consumer.join())
            .await
            .expect("a permanent reply error must not trigger reconnect")
            .unwrap_err();
        server.await.unwrap();
        error
    }

    async fn broadcast_before_shutdown(message: Message) -> Package {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());
            let hello = framed.next().await.unwrap().unwrap();
            assert_eq!(hello.header.cmd, Command::HelloRequest);
            framed
                .send(Package::new(Header::new(Command::HelloResponse, "hello")))
                .await
                .unwrap();
            // No broadcast ACK: the caller must only wait for its local write.
            let broadcast = framed.next().await;
            while let Some(frame) = framed.next().await {
                assert_eq!(frame.unwrap().header.cmd, Command::ClientGoodbyeRequest);
            }
            broadcast
        });
        let client = TcpClient::new(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_reconnect(crate::config::ReconnectPolicy::default().with_max_retries(0)),
        )
        .unwrap();
        let producer = client.producer("broadcast-test").await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), producer.broadcast(message))
            .await
            .expect("broadcast must not wait for a server ACK")
            .unwrap();
        producer.shutdown();
        producer.join().await.unwrap();

        let package = tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .expect("broadcast must reach the socket before shutdown")
            .unwrap();
        assert_eq!(package.header.cmd, Command::BroadcastMessageToServer);
        package
    }

    #[tokio::test]
    async fn broadcast_is_written_before_shutdown() {
        let message = crate::EventMeshMessage::new("orders", "created").unwrap();
        let package = broadcast_before_shutdown(Message::EventMesh(message.clone())).await;
        let received = decode_message(&package).unwrap().into_event_mesh().unwrap();
        assert_eq!(received.topic(), message.topic());
        assert_eq!(received.content(), message.content());
    }

    #[cfg(feature = "cloud_events")]
    #[tokio::test]
    async fn cloud_event_broadcast_is_written_before_shutdown() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("broadcast")
            .source("urn:test")
            .ty("created")
            .subject("orders")
            .data(
                "application/cloudevents+json",
                serde_json::json!({"id": 42}),
            )
            .build()
            .unwrap();
        let package = broadcast_before_shutdown(Message::CloudEvent(event.clone())).await;
        let received = decode_message(&package).unwrap();
        assert!(matches!(received, Message::CloudEvent(received) if received == event));
    }

    #[tokio::test]
    async fn local_encoding_errors_preserve_the_connection_and_pending_rpcs() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (pending_tx, pending_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());
            let hello = framed.next().await.unwrap().unwrap();
            assert_eq!(hello.header.cmd, Command::HelloRequest);
            framed
                .send(Package::new(Header::new(Command::HelloResponse, "hello")))
                .await
                .unwrap();
            let pending = framed.next().await.unwrap().unwrap();
            assert_eq!(pending.header.cmd, Command::AsyncMessageToServer);
            pending_tx.send(()).unwrap();
            // Wait for the next valid message before acknowledging either RPC.
            let next = framed.next().await.unwrap().unwrap();
            assert_eq!(next.header.cmd, Command::AsyncMessageToServer);
            assert_eq!(
                decode_message(&next)
                    .unwrap()
                    .into_event_mesh()
                    .unwrap()
                    .content(),
                "after"
            );
            for package in [next, pending] {
                framed
                    .send(Package::new(Header::new(
                        Command::AsyncMessageToServerAck,
                        package.header.seq.unwrap(),
                    )))
                    .await
                    .unwrap();
            }
            while framed.next().await.is_some() {}
        });
        let client = TcpClient::new(
            TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                .with_reconnect(crate::config::ReconnectPolicy::default().with_max_retries(0)),
        )
        .unwrap();
        let producer = client.producer("encoding-test").await.unwrap();
        let send = |content| crate::EventMeshMessage::new("orders", content).unwrap();
        let check = async {
            pending_rx.await.unwrap();
            // A 4 MiB body plus its envelope exceeds the frame limit.
            let oversized = || send("x".repeat(4 * 1024 * 1024));
            for result in [
                producer.publish(oversized()).await.map(|_| ()),
                producer.broadcast(oversized()).await,
                producer.request_reply(oversized()).await.map(|_| ()),
            ] {
                assert!(
                    matches!(&result, Err(Error::InvalidArgument(reason))
                    if reason.contains("exceeds limit")),
                    "{result:?}"
                );
            }
            producer.publish(send("after".into())).await.unwrap();
        };
        let (pending, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(producer.publish(send("before".into())), check)
        })
        .await
        .unwrap();
        pending.unwrap();
        producer.shutdown();
        producer.join().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn publisher_join_reports_redirect_with_and_without_a_push_handler() {
        use crate::transport::tcp::frame::RedirectInfo;

        for with_handler in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut framed = Framed::new(stream, TcpCodec::new());
                let hello = framed.next().await.unwrap().unwrap();
                assert_eq!(hello.header.cmd, Command::HelloRequest);
                framed
                    .send(Package::new(Header::new(Command::HelloResponse, "hello")))
                    .await
                    .unwrap();
                let mut header = Header::new(Command::RedirectToClient, "redirect");
                header.seq = None;
                framed
                    .send(
                        Package::new(header).with_body(PackageBody::RedirectInfo(RedirectInfo {
                            ip: "10.0.0.10".into(),
                            port: 10000,
                        })),
                    )
                    .await
                    .unwrap();
            });
            let client = TcpClient::new(
                TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())
                    .with_reconnect(crate::config::ReconnectPolicy::default().with_max_retries(0)),
            )
            .unwrap();
            let group = "publisher";
            let producer = if with_handler {
                let (tx, _rx) = mpsc::unbounded_channel();
                client
                    .producer_with_handler(group, ResponseHandler(tx))
                    .await
                    .unwrap()
            } else {
                client.producer(group).await.unwrap()
            };
            server.await.unwrap();
            let error = tokio::time::timeout(Duration::from_secs(2), producer.join())
                .await
                .unwrap()
                .unwrap_err();
            assert!(
                matches!(&error, Error::TcpRedirect { ip, port: 10000 } if ip == "10.0.0.10"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn full_size_replies_and_pushes_leave_concurrent_publish_usable() {
        use tokio_util::codec::Encoder;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (pending_tx, pending_rx) = oneshot::channel();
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
            let pending = socket.next().await.unwrap().unwrap();
            assert_eq!(pending.header.cmd, Command::AsyncMessageToServer);
            pending_tx.send(()).unwrap();
            let request = socket.next().await.unwrap().unwrap();
            assert_eq!(request.header.cmd, Command::RequestToServer);
            for seq in [request.header.seq.unwrap(), "push".to_owned()] {
                // A 4 MiB delivery fits, but echoing it with the longer
                // RESPONSE_TO_CLIENT_ACK command would exceed the limit.
                let mut header = Header::new(Command::ResponseToClient, &seq);
                header.set_property("protocoltype", "eventmeshmessage");
                let mut bytes = bytes::BytesMut::new();
                TcpCodec
                    .encode(Package::new(header.clone()), &mut bytes)
                    .unwrap();
                let mut body = r#"{"topic":"orders","body":"reply"}"#.to_owned();
                body.extend(std::iter::repeat_n(
                    ' ',
                    4 * 1024 * 1024 - bytes.len() - body.len(),
                ));
                socket
                    .send(Package::new(header).with_body(PackageBody::Text(body)))
                    .await
                    .unwrap();
                let ack = socket.next().await.unwrap().unwrap();
                assert_eq!(ack.header.cmd, Command::ResponseToClientAck);
                assert_eq!(ack.header.seq, Some(seq));
                assert!(ack.header.properties.is_empty());
                assert!(matches!(ack.body, PackageBody::Empty));
            }
            // A failed ACK would have closed the socket and lost this receipt.
            socket
                .send(Package::new(Header::new(
                    Command::AsyncMessageToServerAck,
                    pending.header.seq.unwrap(),
                )))
                .await
                .unwrap();
            while let Some(frame) = socket.next().await {
                assert_eq!(frame.unwrap().header.cmd, Command::ClientGoodbyeRequest);
            }
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let producer = TcpClient::new(TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap()))
            .unwrap()
            .producer_with_handler("publisher", ResponseHandler(tx))
            .await
            .unwrap();
        let send = |body| crate::EventMeshMessage::new("orders", body).unwrap();
        let (receipt, reply) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(producer.publish(send("pending")), async {
                pending_rx.await.unwrap();
                producer.request_reply(send("request")).await
            })
        })
        .await
        .unwrap();
        receipt.unwrap();
        for message in [reply.unwrap(), rx.try_recv().unwrap()] {
            assert_eq!(message.into_event_mesh().unwrap().content(), "reply");
        }
        producer.shutdown();
        producer.join().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn producer_with_handler_receives_unsolicited_server_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ack_tx, ack_rx) = oneshot::channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());
            let hello = framed.next().await.unwrap().unwrap();
            assert_eq!(hello.header.cmd, Command::HelloRequest);
            framed
                .send(Package::new(Header::new(Command::HelloResponse, "hello")))
                .await
                .unwrap();

            let mut header = Header::new(Command::ResponseToClient, "server-push");
            header.set_property("protocoltype", "eventmeshmessage");
            header.code = 0;
            framed
                .send(Package {
                    header,
                    body: PackageBody::Text(
                        serde_json::json!({"topic": "push-topic", "body": "push-body"}).to_string(),
                    ),
                })
                .await
                .unwrap();
            let ack = tokio::time::timeout(Duration::from_secs(2), framed.next())
                .await
                .ok()
                .flatten()
                .and_then(std::result::Result::ok)
                .filter(|package| package.header.cmd == Command::ResponseToClientAck);
            let _ = ack_tx.send(ack);
            while framed.next().await.is_some() {}
        });

        let (tx, mut rx) = mpsc::unbounded_channel();
        let client =
            TcpClient::new(TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap())).unwrap();
        let producer = client
            .producer_with_handler("handler-test", ResponseHandler(tx))
            .await
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .into_event_mesh()
            .unwrap();
        assert_eq!(received.topic(), "push-topic");
        assert_eq!(received.content(), "push-body");
        assert_eq!(
            ack_rx.await.unwrap().unwrap().header.seq.as_deref(),
            Some("server-push")
        );
        producer.shutdown();
        producer.join().await.unwrap();
    }

    async fn request_with_reply(request: Message, mut response: Package) -> Result<Message> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut framed = Framed::new(stream, TcpCodec::new());
            let hello = framed.next().await.unwrap().unwrap();
            framed
                .send(Package::new(Header::new(
                    Command::HelloResponse,
                    hello.header.seq.unwrap(),
                )))
                .await
                .unwrap();
            let request = framed.next().await.unwrap().unwrap();
            assert_eq!(request.header.cmd, Command::RequestToServer);
            response.header.seq = request.header.seq;
            framed.send(response).await.unwrap();
            let ack = framed.next().await.unwrap().unwrap();
            assert_eq!(ack.header.cmd, Command::ResponseToClientAck);
            while framed.next().await.is_some() {}
        });
        let producer = TcpClient::new(TcpConfig::new(Endpoint::new("127.0.0.1", port).unwrap()))
            .unwrap()
            .producer("reply-dialect")
            .await
            .unwrap();
        let result = producer.request_reply(request).await;
        producer.shutdown();
        producer.join().await.unwrap();
        server.await.unwrap();
        result
    }

    async fn reply_error(protocol: &str, body: &str) -> Error {
        let mut header = Header::new(Command::ResponseToClient, "reply");
        header.set_property("protocoltype", protocol);
        let response = Package::new(header).with_body(PackageBody::Text(body.into()));
        let request = crate::EventMeshMessage::new("orders", "ping").unwrap();
        request_with_reply(request.into(), response)
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn request_reply_preserves_json_decode_errors() {
        let error = reply_error("eventmeshmessage", "{").await;
        assert!(
            matches!(&error, Error::Codec(source) if source.is_eof()),
            "{error}"
        );
    }

    #[tokio::test]
    async fn request_reply_reports_the_invalid_native_field() {
        let error = reply_error(
            "eventmeshmessage",
            r#"{"topic":"orders","body":"payload","properties":{"ttl":"invalid"}}"#,
        )
        .await;
        assert!(matches!(error, Error::InvalidMessage(reason) if reason.contains("ttl")));
    }

    #[tokio::test]
    async fn request_reply_rejects_unknown_protocol_before_parsing_the_body() {
        let error = reply_error("openmessage", "{").await;
        assert!(
            matches!(error, Error::Protocol { transport: "tcp", message } if message.contains("openmessage"))
        );
    }

    #[tokio::test]
    async fn request_reply_distinguishes_cloud_event_decode_and_feature_errors() {
        let error = reply_error("cloudevents", "{").await;
        #[cfg(feature = "cloud_events")]
        assert!(matches!(error, Error::Codec(source) if source.is_eof()));
        #[cfg(not(feature = "cloud_events"))]
        assert!(matches!(error, Error::Unsupported(reason) if reason.contains("cloud_events")));
    }

    #[cfg(feature = "cloud_events")]
    #[tokio::test]
    async fn request_reply_returns_the_reply_dialect_and_preserves_binary_data() {
        use crate::transport::tcp::message;
        use cloudevents::{EventBuilder, EventBuilderV10};

        for cloud_request in [false, true] {
            let native = crate::EventMeshMessage::new("orders", "native payload").unwrap();
            let event = EventBuilderV10::new()
                .id("event")
                .source("urn:test")
                .ty("test")
                .subject("orders")
                .data("application/cloudevents+json", vec![0, 255, 128])
                .build()
                .unwrap();
            let request = if cloud_request {
                let mut request = event.clone();
                request.set_data_unchecked(serde_json::json!({"request": true}));
                Message::CloudEvent(request)
            } else {
                native.clone().into()
            };
            let expected_reply = if cloud_request {
                Message::EventMesh(native.clone())
            } else {
                Message::CloudEvent(event.clone())
            };
            let response = if cloud_request {
                message::build_message_package(native, Command::ResponseToClient).unwrap()
            } else {
                // A peer can still supply a valid data_base64 frame. Do not
                // use the outbound Java compatibility validator for the peer.
                let mut header = Header::new(Command::ResponseToClient, "reply");
                header.set_property("protocoltype", "cloudevents");
                Package::new(header)
                    .with_body(PackageBody::Bytes(serde_json::to_vec(&event).unwrap()))
            };
            let reply = request_with_reply(request, response).await.unwrap();
            match (reply, expected_reply) {
                (Message::EventMesh(actual), Message::EventMesh(expected)) => {
                    assert_eq!(actual.topic(), expected.topic());
                    assert_eq!(actual.content(), expected.content());
                }
                (Message::CloudEvent(actual), Message::CloudEvent(expected)) => {
                    assert_eq!(actual, expected)
                }
                (actual, expected) => {
                    panic!("reply dialect mismatch: {actual:?}, expected {expected:?}")
                }
            }
        }
    }
}
