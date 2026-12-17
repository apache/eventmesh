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

//! The core user-facing message type.

use std::collections::HashMap;
use std::fmt;

use super::delivery::DeliveryContext;
use crate::common::metadata::{is_reserved_property, MSG_TYPE};
use crate::error::{Error, Result};

/// A native EventMesh message with dedicated business fields, extension
/// properties, and an optional read-only delivery context.
///
/// This maps directly to `org.apache.eventmesh.common.EventMeshMessage` on the
/// Java side. It is the primary message type of the SDK; CloudEvents interop is
/// available behind the `cloud_events` feature (see the conversion impls in
/// `transport::grpc::codec`).
///
/// This business model intentionally does not implement serde. Each transport
/// owns a private wire DTO: protobuf for gRPC, form fields for HTTP, and the
/// Java-compatible `body`/`properties` JSON shape for TCP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventMeshMessage {
    pub(crate) biz_seq_no: Option<String>,
    pub(crate) unique_id: Option<String>,
    pub(crate) topic: String,
    pub(crate) content: String,
    pub(crate) props: HashMap<String, String>,
    pub(crate) ttl: Option<i64>,
    pub(crate) data_content_type: Option<String>,
    pub(crate) delivery_context: Option<Box<DeliveryContext>>,
}

impl fmt::Display for EventMeshMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventMeshMessage")
            .field("topic", &self.topic)
            .field("biz_seq_no", &self.biz_seq_no)
            .field("unique_id", &self.unique_id)
            .field("content_len", &self.content.len())
            .field("props", &self.props)
            .finish()
    }
}

impl EventMeshMessage {
    /// Construct a native EventMesh message with its required fields.
    ///
    /// Blank topics are rejected. The model preserves empty payloads received
    /// from other SDKs. HTTP can encode them, but RocketMQ rejects empty bodies.
    ///
    /// ```
    /// use eventmesh::EventMeshMessage;
    ///
    /// let message = EventMeshMessage::new("orders", "created")?
    ///     .with_unique_id("123")
    ///     .with_biz_seq_no("456")
    ///     .with_ttl_millis(5000)
    ///     .with_property("tenant", "west")?;
    /// assert_eq!(message.get_prop("tenant"), Some("west"));
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn new(topic: impl Into<String>, content: impl Into<String>) -> Result<Self> {
        Ok(Self {
            topic: checked_topic(topic.into())?,
            content: content.into(),
            biz_seq_no: None,
            unique_id: None,
            props: HashMap::new(),
            ttl: None,
            data_content_type: None,
            delivery_context: None,
        })
    }

    /// Forward this message to a nonblank topic, discarding the old delivery context.
    ///
    /// Preserves the IDs, payload, media type, TTL and all properties. Use
    /// [`Self::retain_properties`] to select which extensions to forward.
    ///
    /// ```
    /// use eventmesh::EventMeshMessage;
    ///
    /// let message = EventMeshMessage::new("orders", "created")?;
    /// let forwarded = message.retarget("orders.v2")?;
    /// assert_eq!(forwarded.topic(), "orders.v2");
    /// assert_eq!(forwarded.content(), "created");
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn retarget(mut self, topic: impl Into<String>) -> Result<Self> {
        self.topic = checked_topic(topic.into())?;
        self.delivery_context = None;
        Ok(self)
    }

    /// Set the business sequence number.
    #[must_use]
    pub fn with_biz_seq_no(mut self, value: impl Into<String>) -> Self {
        self.biz_seq_no = Some(value.into());
        self
    }

    /// Set the application-level unique ID.
    #[must_use]
    pub fn with_unique_id(mut self, value: impl Into<String>) -> Self {
        self.unique_id = Some(value.into());
        self
    }

    /// Set the EventMesh TTL in milliseconds.
    ///
    /// Publishes, broadcasts and requests require a positive value when sent.
    /// gRPC request/reply also requires a value no greater than `i32::MAX`.
    #[must_use]
    pub fn with_ttl_millis(mut self, ttl: i64) -> Self {
        self.ttl = Some(ttl);
        self
    }

    /// Set the payload's media type, for example `application/json`.
    #[must_use]
    pub fn with_data_content_type(mut self, value: impl Into<String>) -> Self {
        self.data_content_type = Some(value.into());
        self
    }

    /// Return the destination topic.
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// Return the text payload.
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Return the optional business sequence number. Native gRPC and TCP
    /// prefer a nonblank `seqnum` over `bizseqno`. HTTP checks the form's
    /// `bizseqno` first, then `extFields.bizseqno`, then `extFields.seqnum`.
    pub fn biz_seq_no(&self) -> Option<&str> {
        self.biz_seq_no.as_deref()
    }

    /// Return the optional application-level unique ID.
    pub fn unique_id(&self) -> Option<&str> {
        self.unique_id.as_deref()
    }

    /// Return the payload's media type, if supplied. A native HTTP callback
    /// may omit the original type even when the publisher set it.
    pub fn data_content_type(&self) -> Option<&str> {
        self.data_content_type.as_deref()
    }

    /// Inspect protocol and routing metadata from the received delivery.
    ///
    /// Locally built messages have no delivery context. Publishing ignores
    /// this context; the SDK restores routing only when sending a reply.
    pub fn delivery_context(&self) -> Option<&DeliveryContext> {
        self.delivery_context.as_deref()
    }

    /// Return application properties and received extensions, including fields
    /// supplied by storage plugins. EventMesh metadata stays in [`Self::delivery_context`].
    pub fn properties(&self) -> &HashMap<String, String> {
        &self.props
    }

    /// Return the optional EventMesh TTL in milliseconds.
    ///
    /// TTL is stored only in this dedicated field. It is not read from the
    /// extension properties. Runtime timeout semantics depend on the transport.
    pub fn ttl_millis(&self) -> Option<i64> {
        self.ttl
    }

    /// Insert or overwrite an extension property.
    ///
    /// Reserved EventMesh names such as `ttl` and `cluster` return
    /// [`crate::Error::InvalidArgument`]. The SDK passes storage plugin properties
    /// through. Their meaning depends on the destination.
    /// The Java TCP property `msgtype` may be set explicitly for a new TCP
    /// send. A received value stays in the delivery context. HTTP and gRPC
    /// omit this property on new sends.
    /// When encoding a CloudEvents extension for Java Runtime, the SDK requires
    /// a nonempty name made of lowercase ASCII letters and digits.
    pub fn set_prop(
        &mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<&mut Self> {
        let key = key.into();
        validate_property_key(&key)?;
        self.props.insert(key, value.into());
        Ok(self)
    }

    /// Get a property by key.
    pub fn get_prop(&self, key: &str) -> Option<&str> {
        self.props.get(key).map(|s| s.as_str())
    }

    /// Remove a property, returning its previous value if present.
    ///
    /// Dedicated fields such as TTL and the received delivery context are unchanged.
    ///
    /// ```
    /// use eventmesh::EventMeshMessage;
    ///
    /// let mut message = EventMeshMessage::new("orders", "created")?
    ///     .with_property("tenant", "west")?;
    /// assert_eq!(message.remove_prop("tenant").as_deref(), Some("west"));
    /// assert_eq!(message.remove_prop("tenant"), None);
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn remove_prop(&mut self, key: &str) -> Option<String> {
        self.props.remove(key)
    }

    /// Keep only properties for which `keep` returns true.
    ///
    /// Use this before forwarding a received message or returning it as a reply.
    /// Dedicated fields and the delivery context are unchanged.
    ///
    /// ```
    /// use eventmesh::EventMeshMessage;
    ///
    /// let mut message = EventMeshMessage::new("orders", "created")?
    ///     .with_property("tenant", "west")?
    ///     .with_property("internal", "local")?;
    /// message.retain_properties(|key, _| key == "tenant");
    /// assert_eq!(message.get_prop("tenant"), Some("west"));
    /// assert_eq!(message.get_prop("internal"), None);
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn retain_properties(&mut self, mut keep: impl FnMut(&str, &str) -> bool) {
        self.props.retain(|key, value| keep(key, value));
    }

    /// Insert or overwrite a property and return this message.
    ///
    /// Reserved names return [`crate::Error::InvalidArgument`], as with
    /// [`Self::set_prop`].
    pub fn with_property(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self> {
        self.set_prop(key, value)?;
        Ok(self)
    }
}

fn validate_property_key(key: &str) -> Result<()> {
    if key != MSG_TYPE && is_reserved_property(key) {
        return Err(Error::InvalidArgument(format!(
            "{key:?} is reserved message/transport metadata, not a business property"
        )));
    }
    Ok(())
}

fn checked_topic(topic: String) -> Result<String> {
    if topic.trim().is_empty() {
        return Err(Error::InvalidMessage("topic is required".into()));
    }
    Ok(topic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarding_moves_business_fields_and_drops_the_delivery_context() {
        let mut message = EventMeshMessage::new("orders", "created")
            .unwrap()
            .with_biz_seq_no("seq")
            .with_unique_id("id")
            .with_property("tenant", "west")
            .unwrap()
            .with_ttl_millis(5000)
            .with_data_content_type("text/plain");
        let mut expected = message.clone();
        expected.topic = "orders.v2".into();
        message.delivery_context = Some(Box::default());
        let payload = message.content().as_ptr();
        let forwarded = message.retarget("orders.v2").unwrap();
        assert_eq!(forwarded, expected);
        assert_eq!(forwarded.content().as_ptr(), payload);
        assert!(forwarded.retarget(" ").is_err());
    }

    #[test]
    fn retaining_properties_only_filters_extensions() {
        let mut message = EventMeshMessage::new("orders", "created")
            .unwrap()
            .with_unique_id("id")
            .with_ttl_millis(5000)
            .with_property("tenant", "west")
            .unwrap();
        message.delivery_context = Some(Box::default());
        let expected = message.clone();
        message.set_prop("local", "west").unwrap();
        message.set_prop("region", "internal").unwrap();

        message.retain_properties(|key, value| key != "local" && value != "internal");
        assert_eq!(message, expected);
    }

    #[test]
    fn consuming_methods_set_business_fields() {
        let m = EventMeshMessage::new("t", "c")
            .unwrap()
            .with_biz_seq_no("b")
            .with_unique_id("u")
            .with_property("k", "v")
            .unwrap()
            .with_ttl_millis(1000);
        assert_eq!(m.topic(), "t");
        assert_eq!(m.content(), "c");
        assert_eq!(m.unique_id(), Some("u"));
        assert_eq!(m.biz_seq_no(), Some("b"));
        assert_eq!(m.get_prop("k"), Some("v"));
        assert_eq!(m.ttl_millis(), Some(1000));
    }

    #[test]
    fn construction_requires_a_nonblank_topic_but_preserves_empty_content() {
        assert!(EventMeshMessage::new(" ", "content").is_err());
        assert_eq!(EventMeshMessage::new("topic", "").unwrap().content(), "");
        assert_eq!(
            EventMeshMessage::new("topic", "\t").unwrap().content(),
            "\t"
        );
    }

    #[test]
    fn business_properties_reject_reserved_metadata() {
        for key in [
            "ttl",
            "timeout",
            "queueoffset",
            "protocoldesc",
            "sys",
            "passwd",
            "seqnum",
            "datacontenttype",
            "cluster",
            "req0sys",
            "correlation99id",
            "reply99to99client",
        ] {
            let mut message = EventMeshMessage::new("t", "c").unwrap();
            assert!(message.set_prop(key, "value").is_err());
            assert!(message.properties().is_empty());
            assert!(message.delivery_context().is_none());
            assert!(message.with_property(key, "value").is_err());
        }
        let mut message = EventMeshMessage::new("t", "c")
            .unwrap()
            .with_data_content_type("application/json")
            .with_property("requestid", "business-id")
            .unwrap();
        message.set_prop("custom", "value").unwrap();
        assert_eq!(message.get_prop("requestid"), Some("business-id"));
        assert_eq!(message.data_content_type(), Some("application/json"));
    }
}
