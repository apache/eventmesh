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

//! Public EventMesh message models.
//!
//! Producers accept [`EventMeshMessage`], [`Message`] and, with `cloud_events`,
//! a CloudEvent directly. Consumers receive a [`Message`] that preserves the
//! original dialect. Each transport maps [`EventMeshMessage`] to a private
//! protobuf, HTTP form or TCP JSON representation.
//!
//! Native messages expose extension properties separately from their read-only
//! [`DeliveryContext`]. Publishers ignore that context; consumers use the
//! original request context to correlate replies automatically. CloudEvents
//! keep their standard attributes and extensions. Both formats pass through storage
//! plugin properties. Decoders discard `passwd` and `token`.

#[cfg(feature = "cloud_events")]
use crate::error::Error;
use crate::error::Result;

pub use crate::model::{DeliveryContext, EventMeshMessage};

/// Which public event dialect a [`Message`] contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MessageKind {
    /// EventMesh's native message model.
    EventMesh,
    /// A CNCF CloudEvent.
    #[cfg(feature = "cloud_events")]
    CloudEvent,
}

/// A public EventMesh event.
///
/// This enum is intentionally not `serde::Serialize`: serializing an enum
/// would produce an SDK-specific tagged representation, which is not any of
/// the EventMesh protocol wire formats.  The selected transport performs the
/// corresponding protobuf, form, or TCP-frame encoding internally.
/// Debug output omits payloads and extensions, including delivery credentials.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Message {
    /// EventMesh's native envelope.
    ///
    /// Native gRPC payloads must be UTF-8. Arbitrary bytes require CloudEvents.
    EventMesh(EventMeshMessage),
    /// A native CloudEvent.
    ///
    /// The Rust model supports string, boolean and integer extensions directly.
    /// gRPC decodes URI, URI-reference, timestamp and UTF-8 byte extensions as
    /// strings. Other byte extensions cause [`Error::InvalidMessage`] and stop
    /// a subscription stream. Agree on a Base64 string for binary extensions.
    /// This restriction does not apply to the event payload.
    ///
    /// Incoming events omit `passwd` and `token`. Sends strip EventMesh transport
    /// and delivery metadata and blank `seqnum` and `bizseqno` aliases. Replies
    /// restore routing from the current request. Storage plugin extensions pass
    /// through. Use `event.remove_extension(key)` before forwarding to omit one.
    #[cfg(feature = "cloud_events")]
    CloudEvent(cloudevents::Event),
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EventMesh(message) => f
                .debug_struct("EventMesh")
                .field("topic", &message.topic())
                .field("unique_id", &message.unique_id())
                .finish_non_exhaustive(),
            #[cfg(feature = "cloud_events")]
            Self::CloudEvent(event) => {
                use cloudevents::AttributesReader;
                f.debug_struct("CloudEvent")
                    .field("id", &event.id())
                    .field("subject", &event.subject())
                    .finish_non_exhaustive()
            }
        }
    }
}

/// Confirmation returned by a successful EventMesh publish operation.
///
/// EventMesh reports nonzero status codes as [`crate::Error::Server`].
/// An HTTP publish error 15 can still be followed by a Runtime retry.
/// For gRPC batch publishes this confirms that the Runtime accepted the
/// batch. Individual broker writes can still fail asynchronously.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReceipt {
    /// Optional acknowledgement text.
    pub message: Option<String>,
    /// Server response timestamp in milliseconds since the Unix epoch, when supplied.
    pub server_time_millis: Option<i64>,
}

impl PublishReceipt {
    #[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
    pub(crate) fn from_response(
        response: crate::model::PublishResponse,
        fallback: &str,
    ) -> Result<Self> {
        response.ensure_success(fallback)?;
        Ok(Self {
            message: response.message,
            server_time_millis: response.time,
        })
    }
}

impl Message {
    /// Return the dialect stored in this message.
    pub const fn kind(&self) -> MessageKind {
        match self {
            Self::EventMesh(_) => MessageKind::EventMesh,
            #[cfg(feature = "cloud_events")]
            Self::CloudEvent(_) => MessageKind::CloudEvent,
        }
    }

    /// Borrow the native EventMesh message, if this is that dialect.
    pub fn as_event_mesh(&self) -> Option<&EventMeshMessage> {
        match self {
            Self::EventMesh(message) => Some(message),
            #[cfg(feature = "cloud_events")]
            Self::CloudEvent(_) => None,
        }
    }

    /// Convert this message to the EventMesh native model.
    ///
    /// CloudEvents are not silently collapsed here: callers must select a
    /// transport that supports the CloudEvents variant directly.
    pub fn into_event_mesh(self) -> Result<EventMeshMessage> {
        match self {
            Self::EventMesh(message) => Ok(message),
            #[cfg(feature = "cloud_events")]
            Self::CloudEvent(_) => Err(Error::Unsupported(
                "converting CloudEvent to EventMeshMessage loses CloudEvents semantics".into(),
            )),
        }
    }
}

impl From<EventMeshMessage> for Message {
    fn from(message: EventMeshMessage) -> Self {
        Self::EventMesh(message)
    }
}

#[cfg(feature = "cloud_events")]
impl From<cloudevents::Event> for Message {
    fn from(event: cloudevents::Event) -> Self {
        Self::CloudEvent(event)
    }
}
