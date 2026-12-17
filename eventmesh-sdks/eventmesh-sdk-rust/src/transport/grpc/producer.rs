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

//! gRPC producer.

use std::time::Duration;

use tracing::debug;

use super::{codec, GrpcChannel};
use crate::config::validate_group;
use crate::error::{Error, Result};
use crate::message::{Message, PublishReceipt};
use crate::proto_gen::{PbCloudEvent, PbCloudEventBatch};
use crate::transport::validation::validate_nonempty_publish;

/// gRPC publishing capability over a shared channel.
///
/// Enable `cloud_events` to publish CloudEvents 0.3 and 1.0. The gRPC
/// representation preserves each event's declared version and schema.
/// A missing or blank `seqnum` falls back to the HTTP `bizseqno`. Binary data
/// without a declared media type stays untyped. Use decimal strings for
/// extension integers outside the signed 32-bit range.
/// Publishing, batch publishing and requests reject invalid JSON data with
/// [`Error::InvalidMessage`] before making an RPC. When forwarding a Java
/// reply with mislabeled text, set its content type to `text/plain` first.
pub struct GrpcProducer {
    channel: GrpcChannel,
    group: String,
}

impl GrpcProducer {
    /// Create a publishing role for a nonblank producer group over `channel`.
    pub fn new(channel: GrpcChannel, group: impl Into<String>) -> Result<Self> {
        let group = group.into();
        validate_group("producer", &group)?;
        Ok(Self { channel, group })
    }

    /// Publish one event and wait for the EventMesh acknowledgement.
    pub async fn publish(&self, message: impl Into<Message>) -> Result<PublishReceipt> {
        let message = message.into();
        let kind = message.kind();
        let event = self.encode_publish(message)?;
        let response = self.channel.publish(event).await?;
        let receipt =
            PublishReceipt::from_response(codec::to_response(&response), "publish failed")?;
        debug!(?kind, "published event");
        Ok(receipt)
    }

    /// Publish a non-empty, homogeneous batch through gRPC's batch RPC.
    ///
    /// EventMesh and CloudEvents cannot be mixed in one batch because the
    /// Runtime selects one protocol adaptor for the entire batch.
    /// A receipt confirms that the Runtime accepted the batch. Individual
    /// broker sends may still fail asynchronously. Use [`Self::publish`] for
    /// a separate acknowledgement per event.
    pub async fn publish_batch(
        &self,
        messages: impl IntoIterator<Item = impl Into<Message>>,
    ) -> Result<PublishReceipt> {
        let mut messages = messages.into_iter().map(Into::into).peekable();
        let kind = messages
            .peek()
            .ok_or_else(|| {
                Error::InvalidArgument("batch publish requires at least one message".into())
            })?
            .kind();
        let events = messages
            .map(|message| {
                if message.kind() != kind {
                    return Err(Error::Unsupported(
                        "mixed EventMesh and CloudEvents gRPC batches".into(),
                    ));
                }
                self.encode_publish(message)
            })
            .collect::<Result<Vec<_>>>()?;
        let response = self
            .channel
            .batch_publish(PbCloudEventBatch { events })
            .await?;
        PublishReceipt::from_response(codec::to_response(&response), "batch publish failed")
    }

    /// Send an event and await its reply using the configured request timeout.
    ///
    /// The returned variant follows the reply's wire protocol, independently
    /// of the request variant. Receiving a CloudEvent requires `cloud_events`.
    /// In a marked business reply, `statuscode` and `responsemessage` are
    /// business attributes. Java may label plain text replies as JSON. In
    /// that case the SDK preserves the CloudEvent's label and text.
    /// An explicit native or CloudEvent `ttl` must be an integer number of milliseconds
    /// in `1..=i32::MAX`. It controls the Runtime's request separately from
    /// the caller's deadline.
    pub async fn request_reply(&self, message: impl Into<Message>) -> Result<Message> {
        self.request_reply_with_timeout(message, self.channel.config.request_timeout())
            .await
    }

    /// Send an event and await its reply with a per-operation gRPC deadline.
    ///
    /// The reply is decoded as in [`Self::request_reply`]. Expiry is reported
    /// as [`Error::Timeout`](crate::Error::Timeout).
    /// A zero or unencodable gRPC timeout returns [`Error::InvalidArgument`].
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
        let message = message.into();
        validate_request_ttl(&message)?;
        let event = self.encode_publish(message)?;
        let response = self.channel.request_reply(event, timeout).await?;
        codec::decode_request_reply(response)
    }

    fn encode_publish(&self, message: Message) -> Result<PbCloudEvent> {
        match message {
            Message::EventMesh(message) => {
                validate_nonempty_publish(&message)?;
                codec::from_event_mesh_message(message, &self.channel.config, &self.group)
            }
            #[cfg(feature = "cloud_events")]
            Message::CloudEvent(event) => {
                codec::from_cloudevent(event, &self.channel.config, &self.group)
            }
        }
    }
}

// The Runtime parses a request's TTL as a Java int. Regular publishing
// and replies do not have this limit.
fn validate_request_ttl(message: &Message) -> Result<()> {
    #[cfg(feature = "cloud_events")]
    use cloudevents::event::ExtensionValue;

    let ttl = match message {
        Message::EventMesh(message) => match message.ttl_millis() {
            None => return Ok(()),
            Some(value) => i32::try_from(value).ok(),
        },
        #[cfg(feature = "cloud_events")]
        Message::CloudEvent(event) => match event.extension(crate::common::ProtocolKey::TTL) {
            None => return Ok(()),
            Some(ExtensionValue::Integer(value)) => i32::try_from(*value).ok(),
            Some(ExtensionValue::String(value)) => value.parse::<i32>().ok(),
            Some(ExtensionValue::Boolean(_)) => None,
        },
    };
    if !matches!(ttl, Some(1..)) {
        return Err(Error::InvalidMessage(format!(
            "gRPC request ttl must be between 1 and {} milliseconds",
            i32::MAX
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GrpcConfig;
    use crate::EventMeshMessage;

    #[test]
    fn publish_validation_rejects_missing_topic_or_empty_content() {
        assert!(EventMeshMessage::new("", "body").is_err());
        assert!(validate_nonempty_publish(&EventMeshMessage::new("topic", "").unwrap()).is_err());
        assert!(validate_nonempty_publish(&EventMeshMessage::new("topic", " ").unwrap()).is_ok());
    }

    #[tokio::test]
    async fn publishing_operations_reject_invalid_payloads_before_rpc() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = GrpcConfig::new(
            crate::config::Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port())
                .unwrap(),
        )
        .with_request_timeout(Duration::from_millis(10));
        let producer = GrpcProducer::new(
            GrpcChannel::connect_lazy(config).unwrap(),
            "validation-test",
        )
        .unwrap();
        assert!(matches!(
            producer.publish_batch(std::iter::empty::<Message>()).await,
            Err(Error::InvalidArgument(_))
        ));
        #[cfg(feature = "cloud_events")]
        {
            use cloudevents::{EventBuilder, EventBuilderV10};
            let native = EventMeshMessage::new("orders", "created").unwrap();
            let event = EventBuilderV10::new()
                .id("order-1")
                .source("urn:orders")
                .ty("order.created")
                .subject("orders")
                .data("text/plain", "created")
                .build()
                .unwrap();
            let mixed = [Message::from(native), Message::from(event)];
            assert!(matches!(
                producer.publish_batch(mixed).await,
                Err(Error::Unsupported(_))
            ));
        }
        for message in [
            EventMeshMessage::new("orders", "").unwrap(),
            EventMeshMessage::new("orders", "payload")
                .unwrap()
                .with_ttl_millis(0),
        ] {
            assert!(matches!(
                producer.publish(message.clone()).await,
                Err(Error::InvalidMessage(_))
            ));
            assert!(matches!(
                producer.publish_batch([message.clone()]).await,
                Err(Error::InvalidMessage(_))
            ));
            assert!(matches!(
                producer
                    .request_reply_with_timeout(message, Duration::from_millis(10))
                    .await,
                Err(Error::InvalidMessage(_))
            ));
        }
        #[cfg(feature = "cloud_events")]
        for payload in [
            cloudevents::Data::String("pong".into()),
            cloudevents::Data::Binary(b"pong".to_vec()),
        ] {
            use cloudevents::{EventBuilder, EventBuilderV10};
            let event = EventBuilderV10::new()
                .id("wrong-content-type")
                .source("urn:orders")
                .ty("test")
                .subject("orders")
                .data("application/order+json", payload)
                .build()
                .unwrap();
            assert!(matches!(
                producer.publish(event.clone()).await,
                Err(Error::InvalidMessage(_))
            ));
            assert!(matches!(
                producer.publish_batch([event.clone()]).await,
                Err(Error::InvalidMessage(_))
            ));
            assert!(matches!(
                producer.request_reply(event).await,
                Err(Error::InvalidMessage(_))
            ));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(10), listener.accept())
                .await
                .is_err(),
            "invalid operations must not initiate an RPC"
        );
    }
}
