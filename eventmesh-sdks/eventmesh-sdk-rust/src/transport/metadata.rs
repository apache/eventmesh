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

//! Inbound metadata separation and outbound transport/reply metadata policy.

use std::collections::HashMap;

#[cfg(any(feature = "http-client", feature = "tcp"))]
use crate::common::metadata::{classify, WireAttribute};
use crate::common::metadata::{is_reserved_property, is_sensitive};
use crate::common::ProtocolKey;
use crate::DeliveryContext;

// The codec selects the order. Both spellings denote one business sequence,
// independent of the TCP frame sequence and the deduplication ID.
#[cfg(any(feature = "grpc", feature = "tcp"))]
pub(super) const SEQNUM_FIRST: [&str; 2] = ["seqnum", "bizseqno"];
#[cfg(feature = "http-client")]
pub(super) const BIZSEQNO_FIRST: [&str; 2] = ["bizseqno", "seqnum"];

/// HTTP and gRPC need a nonblank value for each business ID. TCP leaves
/// absent IDs unset and correlates requests with a separate frame sequence.
#[cfg(any(feature = "grpc", feature = "http-client"))]
pub(super) fn id_or_generate(value: Option<String>) -> String {
    value
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(crate::common::util::generate_business_id)
}

impl DeliveryContext {
    #[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
    pub(crate) fn take_from(attributes: &mut HashMap<String, String>) -> Self {
        let mut context = Self {
            protocol_type: attributes.remove(ProtocolKey::PROTOCOL_TYPE),
            protocol_version: attributes.remove(ProtocolKey::PROTOCOL_VERSION),
            protocol_description: attributes.remove(ProtocolKey::PROTOCOL_DESC),
            attributes: HashMap::new(),
        };
        attributes.retain(|key, value| {
            if is_sensitive(key) {
                false
            } else if is_reserved_property(key) {
                context
                    .attributes
                    .insert(key.clone(), std::mem::take(value));
                false
            } else {
                true
            }
        });
        context
    }

    // These names describe the Runtime only in HTTP headers. Same-named
    // extensions in the event body remain application properties.
    #[cfg(feature = "http-client")]
    pub(crate) fn insert_http_header(&mut self, key: &str, value: String) {
        match key {
            "eventmeshcluster" | "eventmeship" | "eventmeshenv" | "eventmeshidc" => {
                self.attributes.entry(key.to_string()).or_insert(value);
            }
            _ => self.insert_missing(key, value),
        }
    }

    #[cfg(any(feature = "http-client", feature = "tcp"))]
    pub(crate) fn insert_missing(&mut self, key: &str, value: String) {
        match key {
            ProtocolKey::PROTOCOL_TYPE => {
                self.protocol_type.get_or_insert(value);
            }
            ProtocolKey::PROTOCOL_VERSION => {
                self.protocol_version.get_or_insert(value);
            }
            ProtocolKey::PROTOCOL_DESC => {
                self.protocol_description.get_or_insert(value);
            }
            _ if !is_sensitive(key) && classify(key) != WireAttribute::Message => {
                self.attributes.entry(key.to_string()).or_insert(value);
            }
            _ => {}
        }
    }

    #[cfg(feature = "tcp")]
    pub(crate) fn reply_attributes(&self) -> impl Iterator<Item = (&String, &String)> {
        self.attributes
            .iter()
            .filter(|(key, _)| classify(key) == WireAttribute::ReplyRoute)
    }

    #[cfg(feature = "tcp")]
    pub(crate) fn into_reply_attributes(self) -> impl Iterator<Item = (String, String)> {
        self.attributes
            .into_iter()
            .filter(|(key, _)| classify(key) == WireAttribute::ReplyRoute)
    }
}

/// Decode native wire attributes into their owning fields. Business properties
/// are the remainder; protocol/routing context can never be published as props.
pub(crate) fn decode_native_message(
    mut message: crate::EventMeshMessage,
    mut attributes: HashMap<String, String>,
    sequence_keys: [&str; 2],
) -> crate::Result<crate::EventMeshMessage> {
    apply_native_fields(&mut message, &mut attributes, sequence_keys)?;
    message.data_content_type = attributes.remove("datacontenttype");
    // Topic and content already came from each protocol's authoritative fields.
    for key in ["topic", "subject", "content"] {
        attributes.remove(key);
    }
    message.delivery_context = Some(Box::new(crate::DeliveryContext::take_from(&mut attributes)));
    message.props = attributes;
    Ok(message)
}

/// Extract IDs and TTL for incoming messages and TCP replies. Explicit fields
/// take precedence. Consume both sequence aliases even when an ID is present.
pub(super) fn apply_native_fields(
    message: &mut crate::EventMeshMessage,
    attributes: &mut HashMap<String, String>,
    [preferred, alias]: [&str; 2],
) -> crate::Result<()> {
    let ttl = attributes
        .remove(ProtocolKey::TTL)
        .map(|value| {
            value.parse().map_err(|_| {
                crate::Error::InvalidMessage(
                    "wire ttl must be an integer number of milliseconds fitting in i64".into(),
                )
            })
        })
        .transpose()?;
    message.biz_seq_no = [
        message.biz_seq_no.take(),
        attributes.remove(preferred),
        attributes.remove(alias),
    ]
    .into_iter()
    .flatten()
    .find(|value| !value.trim().is_empty());
    let unique_id = attributes.remove("uniqueid");
    message.ttl = message.ttl.or(ttl);
    if message.unique_id.is_none() {
        message.unique_id = unique_id;
    }
    Ok(())
}

/// Use the destination's spelling first. A forwarded event can have only the
/// other transport's spelling, and a blank value is not a business ID.
#[cfg(feature = "cloud_events")]
pub(super) fn cloud_event_sequence<'a>(
    event: &'a cloudevents::Event,
    sequence_keys: [&str; 2],
) -> Option<&'a cloudevents::event::ExtensionValue> {
    sequence_keys
        .into_iter()
        .filter_map(|key| event.extension(key))
        .find(|id| !is_blank(id))
}

#[cfg(feature = "cloud_events")]
fn is_blank(value: &cloudevents::event::ExtensionValue) -> bool {
    matches!(value, cloudevents::event::ExtensionValue::String(s) if s.trim().is_empty())
}

// Runtime also validates the unused alias. Selecting the nonblank ID alone
// still leaves a blank extension that can cause the entire publish to fail.
#[cfg(feature = "cloud_events")]
pub(super) fn is_blank_sequence(key: &str, value: &cloudevents::event::ExtensionValue) -> bool {
    matches!(key, "seqnum" | "bizseqno") && is_blank(value)
}

/// Strip credentials from structured callbacks before exposing the event.
#[cfg(all(
    feature = "cloud_events",
    any(feature = "http-client", feature = "tcp")
))]
pub(super) fn sanitize_cloud_event(mut event: cloudevents::Event) -> cloudevents::Event {
    for key in crate::common::metadata::SENSITIVE_KEYS {
        event.remove_extension(key);
    }
    event
}

/// Prepare an owned CloudEvent for a new operation without carrying an earlier client's
/// authentication, identity, or delivery route onto the destination transport.
#[cfg(all(
    feature = "cloud_events",
    any(feature = "http-client", feature = "tcp")
))]
pub(crate) fn outbound_cloud_event(
    mut event: cloudevents::Event,
    keep_route: impl Fn(&str) -> bool,
) -> crate::Result<cloudevents::Event> {
    // The extension iterator borrows the event. Only copy keys to remove,
    // leaving the payload and retained values in place.
    let mut discarded = Vec::new();
    for (key, value) in event.iter_extensions() {
        let remove = match classify(key) {
            WireAttribute::Transport | WireAttribute::Storage => true,
            WireAttribute::ReplyRoute => !keep_route(key),
            WireAttribute::Message => is_blank_sequence(key, value),
        };
        if remove {
            discarded.push(key.to_owned());
        } else {
            super::validation::validate_cloud_event_extension(&event, key)?;
        }
    }
    for key in discarded {
        event.remove_extension(&key);
    }
    Ok(event)
}
