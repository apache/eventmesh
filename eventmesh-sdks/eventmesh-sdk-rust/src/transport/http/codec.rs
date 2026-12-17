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

//! Codec for the EventMesh HTTP wire format.
//!
//! All HTTP request bodies are `application/x-www-form-urlencoded`. Native
//! payloads are placed verbatim in `content`. HTTP-origin CloudEvents use
//! structured JSON. gRPC webhooks carry only CloudEvent data, so use a gRPC
//! stream for CloudEvents published over gRPC.
//! This mirrors the Java SDK's `EventMeshMessageProducer` /
//! `CloudEventProducer` / `EventMeshHttpConsumer` wire format.
//!
//! # Building a custom webhook endpoint
//!
//! Besides the built-in [`WebhookServer`](crate::transport::http::WebhookServer),
//! you can host your own HTTP endpoint (axum, actix, plain hyper, …) and decode
//! runtime pushes with these framework-agnostic helpers:
//!
//! - [`parse_push_body`] — parse the form-urlencoded push body into a
//!   [`PushMessageRequestBody`].
//! - [`PushMessageRequestBody::to_message`] — decode it with the request
//!   headers into a [`Message`], preserving its EventMesh or CloudEvents dialect.
//! - [`WebhookReply`] — acknowledge delivery with [`WebhookReply::ok()`]
//!   (code 1) or request redelivery with [`WebhookReply::retry`] (code 2).
//!
//! See the `http_consumer_custom` example for a complete, runnable version.

use std::collections::HashMap;

use http::HeaderMap;
use serde::{Deserialize, Serialize};

#[cfg(test)]
use crate::common::status_code::RequestCode;
#[cfg(feature = "cloud_events")]
use crate::common::util::generate_business_id;
use crate::common::{ProtocolKey, DEFAULT_MESSAGE_TTL, SDK_LANGUAGE};
use crate::config::{Credentials, Identity};
use crate::error::{Error, Result};
use crate::message::Message;
use crate::model::{EventMeshMessage, EventMeshProtocolType, PublishResponse};
use crate::subscription::Subscription;
use crate::transport::metadata::{id_or_generate, BIZSEQNO_FIRST};

/// Runtime resolves the command version independently of the message protocol.
const HTTP_COMMAND_VERSION: &str = "1.0";

/// Native EventMesh messages and webhook control requests use protocol 1.0.
pub(super) const NATIVE_PROTOCOL_VERSION: &str = "1.0";

/// Runtime endpoint paths (mirrors `RequestURI.java`).
///
/// The EventMesh HTTP server has two routing mechanisms, checked in this order:
///
/// 1. **Path-based** (`HandlerService`): requests whose URI *starts-with* a
///    registered path are dispatched to that path's processor and the code
///    header is never consulted. `/eventmesh/subscribe/local` and
///    `/eventmesh/unsubscribe/local` are registered this way
///    (`LocalSubscribeEventProcessor` / `LocalUnSubscribeEventProcessor`).
///    These path handlers parse the body as JSON: a form-urlencoded `topic`
///    field becomes a string value that cannot be deserialized as
///    `List<Subscription>`, so **form-based subscribe/unsubscribe must
///    avoid these paths**.
/// 2. **Code-header-based** (`httpRequestProcessorTable`): if no path matches,
///    the runtime reads the `code` header and looks up the processor by request
///    code (SUBSCRIBE, UNSUBSCRIBE, MSG_SEND_ASYNC, HEARTBEAT, …).
///
/// Because this SDK sends `application/x-www-form-urlencoded` bodies (matching
/// the Java SDK), **all** operations — publish, subscribe, unsubscribe, and
/// heartbeat — use a path such as [`uri::ROOT`] so the request falls through to code-header
/// dispatch. Posting to a path-based handler with a form body breaks body
/// decoding on the runtime side.
pub mod uri {
    /// Root path — matches no path-based handler, forcing code-header routing.
    pub const ROOT: &str = "/";
    /// Heartbeat — no dedicated path handler; any non-matching path works.
    pub const HEARTBEAT: &str = "/eventmesh/heartbeat";
}

/// The JSON reply body returned by the EventMesh runtime for publish /
/// subscribe / heartbeat operations.
///
/// Mirrors `org.apache.eventmesh.common.protocol.http.body.Body`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EventMeshRetObj {
    #[serde(rename = "retCode")]
    pub ret_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "retMsg")]
    pub ret_msg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "resTime")]
    pub res_time: Option<i64>,
}

impl From<EventMeshRetObj> for PublishResponse {
    fn from(obj: EventMeshRetObj) -> Self {
        PublishResponse::new("http", Some(obj.ret_code.into()), obj.ret_msg, obj.res_time)
    }
}

/// The JSON body returned by a webhook consumer to acknowledge a pushed
/// message. The runtime reads `retCode` (`ProtocolKey.RETCODE`) from this
/// JSON to determine delivery success, so the field names **must** be
/// camelCase.
#[derive(Debug, Clone, Serialize)]
pub struct WebhookReply {
    /// EventMesh client acknowledgement code.
    #[serde(rename = "retCode")]
    pub ret_code: i32,
    /// Optional acknowledgement description.
    #[serde(skip_serializing_if = "Option::is_none", rename = "retMsg")]
    pub ret_msg: Option<String>,
}

impl WebhookReply {
    /// Return a successful-delivery acknowledgement.
    pub fn ok() -> Self {
        Self {
            ret_code: crate::common::status_code::ClientRetCode::Ok as i32,
            ret_msg: Some("OK".into()),
        }
    }

    /// Ask EventMesh to retry delivery with an explanatory message.
    pub fn retry(msg: impl Into<String>) -> Self {
        Self {
            ret_code: crate::common::status_code::ClientRetCode::Retry as i32,
            ret_msg: Some(msg.into()),
        }
    }
}

/// The form-urlencoded body pushed by the runtime to a consumer's webhook URL.
///
/// Mirrors `PushMessageRequestBody`. The form includes the payload in
/// `content` and optional JSON-encoded metadata in `extFields`.
/// Debug output omits both the raw event body and delivery metadata.
#[derive(Clone, Deserialize)]
pub struct PushMessageRequestBody {
    /// Business payload, or a structured CloudEvent for HTTP-origin pushes.
    pub content: String,
    /// Optional business sequence number.
    #[serde(default)]
    pub bizseqno: Option<String>,
    /// Optional application-level unique ID.
    #[serde(default, rename = "uniqueId")]
    pub unique_id: Option<String>,
    /// Optional runtime-generated random number.
    #[serde(default, rename = "randomNo")]
    pub random_no: Option<String>,
    /// Optional destination topic.
    #[serde(default)]
    pub topic: Option<String>,
    /// Raw JSON-encoded `Map<String,String>` of extension attributes.
    /// May include credentials. Use [`Self::to_message`] for filtered metadata.
    #[serde(default, rename = "extFields")]
    pub extfields: Option<String>,
}

impl std::fmt::Debug for PushMessageRequestBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushMessageRequestBody")
            .field("topic", &self.topic)
            .field("content_len", &self.content.len())
            .finish_non_exhaustive()
    }
}

impl PushMessageRequestBody {
    /// Decode a webhook delivery into the public [`Message`] envelope.
    ///
    /// Uses the `protocoltype` HTTP header, falling back to `extFields` when
    /// the header is absent. If neither declares a protocol, the delivery is
    /// treated as a native EventMesh message. This is the same decoder used
    /// by the built-in webhook server.
    ///
    /// Both dialects discard `passwd` and `token` from the decoded message.
    /// Native messages retain Runtime instance headers (`eventmeshcluster`,
    /// `eventmeship`, `eventmeshenv` and `eventmeshidc`) in
    /// [delivery context](EventMeshMessage::delivery_context). Properties
    /// with the same names in `extFields` remain business data.
    ///
    /// For native gRPC Protobuf callbacks, Runtime 1.12.0 converts the
    /// serialized `Any` to text before form encoding. Decoding the form
    /// successfully cannot establish that the original bytes survived.
    ///
    /// Decoding structured HTTP CloudEvents requires the `cloud_events` feature.
    /// For a non-JSON media type such as `application/json-seq`, a plain
    /// `data` string stays text and explicit Base64 data stays binary.
    /// Base64 data without a media type also stays binary.
    /// CloudEvents sent to a gRPC webhook return [`crate::Error::Unsupported`]
    /// even with that feature enabled. The Runtime sends only the event data
    /// and omits the original event ID, source, type and spec version.
    /// An invalid `protocoltype` header, malformed `extFields`, conflicting
    /// protocol sources, and unknown protocols return [`crate::Error::Protocol`]. Invalid
    /// CloudEvents JSON returns [`crate::Error::Codec`].
    ///
    /// ```
    /// use eventmesh::http::codec::parse_push_body;
    /// use http::HeaderMap;
    ///
    /// let headers = HeaderMap::new();
    /// let push = parse_push_body("topic=orders&content=created")?;
    /// let message = push.to_message(&headers)?;
    /// assert_eq!(message.as_event_mesh().unwrap().content(), "created");
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn to_message(&self, headers: &HeaderMap) -> Result<Message> {
        self.to_message_for_group(headers, None)
    }

    pub(super) fn to_message_for_group(
        &self,
        headers: &HeaderMap,
        expected_group: Option<&str>,
    ) -> Result<Message> {
        let header_protocol_type = headers
            .get(ProtocolKey::PROTOCOL_TYPE)
            .map(|value| {
                value.to_str().map_err(|error| Error::Protocol {
                    transport: "http",
                    message: format!("invalid protocoltype header: {error}"),
                })
            })
            .transpose()?;
        let extensions = self.extensions()?;
        // Runtime sets the delivery group on the outer form. An embedded
        // CloudEvent may carry routing attributes from a previous delivery.
        if let (Some(expected), Some(actual)) = (expected_group, extensions.get("rsp0group")) {
            if actual != expected {
                return Err(Error::Protocol {
                    transport: "http",
                    message: "webhook delivery targets a different consumer group".into(),
                });
            }
        }
        let extension_protocol_type = extensions
            .get(ProtocolKey::PROTOCOL_TYPE)
            .map(String::as_str);

        if let (Some(header), Some(extension)) = (header_protocol_type, extension_protocol_type) {
            if header != extension {
                return Err(Error::Protocol {
                    transport: "http",
                    message: format!(
                        "conflicting protocoltype values: header={header:?}, \
                         extFields={extension:?}"
                    ),
                });
            }
        }

        // Runtime HTTP pushes created from an HttpCommand do not carry the
        // original `protocoltype` as an HTTP header. They do retain all
        // CloudEvent extensions in the form-level `extFields`, including
        // `protocoltype`, so consult that field before applying the legacy
        // native-message default.
        let protocol_type = header_protocol_type
            .or(extension_protocol_type)
            .unwrap_or(EventMeshProtocolType::EventMeshMessage.as_str());

        if protocol_type == EventMeshProtocolType::CloudEvents.as_str() {
            #[cfg(feature = "cloud_events")]
            {
                let grpc_push = headers
                    .get(ProtocolKey::PROTOCOL_DESC)
                    .is_some_and(|value| value == ProtocolKey::PROTOCOL_DESC_GRPC_CLOUD_EVENT)
                    || extensions
                        .get(ProtocolKey::PROTOCOL_DESC)
                        .is_some_and(|value| value == ProtocolKey::PROTOCOL_DESC_GRPC_CLOUD_EVENT);
                // The data can itself be a CloudEvent. Do not mistake a
                // nested event for the missing outer envelope.
                if grpc_push {
                    return Err(Error::Unsupported(
                        "gRPC webhooks omit CloudEvent attributes. Use a gRPC stream to receive the full event".into(),
                    ));
                }
                return decode_cloud_event(&self.content).map(Message::CloudEvent);
            }

            #[cfg(not(feature = "cloud_events"))]
            return Err(Error::Unsupported(
                "received a CloudEvent without the 'cloud_events' feature enabled".into(),
            ));
        }

        if protocol_type != EventMeshProtocolType::EventMeshMessage.as_str() {
            return Err(Error::Protocol {
                transport: "http",
                message: format!("unsupported protocoltype {protocol_type:?}"),
            });
        }

        let mut message = self.native_message(extensions)?;
        if let Some(context) = message.delivery_context.as_mut() {
            for (key, value) in headers {
                if let Ok(value) = value.to_str() {
                    context.insert_http_header(key.as_str(), value.to_string());
                }
            }
        }
        Ok(Message::EventMesh(message))
    }

    /// Decode the pushed body into an [`EventMeshMessage`].
    ///
    /// This explicitly selects the native dialect. Use [`Self::to_message`]
    /// to detect the dialect from the request headers and body metadata.
    ///
    /// The `content` field is **always** treated as the business payload —
    /// the Runtime puts the original user payload there, not a serialized
    /// `EventMeshMessage`.  Message metadata (`topic`, `bizseqno`,
    /// `uniqueId`, `extFields`) is taken from the form-level fields. A missing
    /// or blank `bizseqno` falls back to the first nonblank value from
    /// `extFields.bizseqno` and `extFields.seqnum`. Wire TTL
    /// is extracted into the dedicated TTL field and excluded from properties;
    /// a present value that cannot be parsed as i64 is rejected.
    ///
    /// Content type is available only if Runtime includes `datacontenttype`
    /// in `extFields`. With RocketMQ, Runtime can omit it from native HTTP
    /// callbacks. The HTTP request content type describes the form itself.
    pub fn to_event_mesh_message(&self) -> Result<EventMeshMessage> {
        self.native_message(self.extensions()?)
    }

    fn extensions(&self) -> Result<HashMap<String, String>> {
        match self.extfields.as_deref().map(str::trim) {
            None | Some("") => Ok(HashMap::new()),
            Some(fields) => serde_json::from_str(fields).map_err(|error| Error::Protocol {
                transport: "http",
                message: format!("failed to parse extFields JSON: {error}"),
            }),
        }
    }

    fn native_message(&self, props: HashMap<String, String>) -> Result<EventMeshMessage> {
        let topic = self
            .topic
            .clone()
            .ok_or_else(|| Error::InvalidMessage("topic is required".into()))?;
        let mut message = EventMeshMessage::new(topic, self.content.clone())?;
        message.biz_seq_no = self.bizseqno.clone();
        message.unique_id = self.unique_id.clone();
        crate::transport::decode_native_message(message, props, BIZSEQNO_FIRST)
    }
}

#[cfg(feature = "cloud_events")]
fn decode_cloud_event(content: &str) -> Result<cloudevents::Event> {
    use cloudevents::AttributesWriter;
    use serde_json::Value;

    let mut envelope: Value = serde_json::from_str(content)?;
    let base64 = match envelope.get("specversion").and_then(Value::as_str) {
        Some("1.0") => envelope.get("data_base64").is_some(),
        Some("0.3") => envelope
            .get("datacontentencoding")
            .and_then(Value::as_str)
            .is_some_and(|encoding| encoding.eq_ignore_ascii_case("base64")),
        _ => false,
    };
    // cloudevents-sdk 0.9 infers JSON from missing types and prefixes like
    // application/json-seq. Use our JSON rules and preserve the original label.
    let untyped_binary = base64 && envelope.get("datacontenttype").is_none_or(Value::is_null);
    let original = match envelope.get_mut("datacontenttype") {
        Some(Value::String(media)) if crate::transport::validation::is_json_content_type(media) => {
            Some(std::mem::replace(media, "application/json".into()))
        }
        Some(Value::String(media)) => {
            Some(std::mem::replace(media, "application/octet-stream".into()))
        }
        _ => None,
    };
    if untyped_binary {
        envelope["datacontenttype"] = "application/octet-stream".into();
    }
    let mut event: cloudevents::Event = serde_json::from_value(envelope)?;
    if untyped_binary {
        event.set_datacontenttype(None::<String>);
    } else if let Some(media) = original {
        event.set_datacontenttype(Some(media));
    }
    Ok(crate::transport::metadata::sanitize_cloud_event(event))
}

// ---------- Encoding helpers (producer side) ----------

/// Build the HTTP headers for a request.
///
/// Identity fields (`env`, `idc`, `sys`, `pid`, `ip`, `username`, `passwd`,
/// `language`, and the optional `token`) are sent as HTTP headers, mirroring
/// the Java SDK's `EventMeshMessageProducer.buildCommonPostParam` /
/// `EventMeshHttpConsumer.buildCommonRequestParam` and the runtime's
/// `ProtocolKey.ClientInstanceKey` handling. The runtime reads identity
/// exclusively from headers — never from the form body.
pub fn build_headers(
    code: i32,
    protocol_type: EventMeshProtocolType,
    protocol_version: &str,
    identity: &Identity,
    credentials: &Credentials,
) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("code", code.to_string()),
        ("env", identity.env().to_string()),
        ("idc", identity.idc().to_string()),
        ("sys", identity.system().to_string()),
        ("pid", identity.process_id().to_string()),
        ("ip", identity.ip().to_string()),
        ("username", credentials.username().to_string()),
        ("passwd", credentials.password().to_string()),
        ("language", SDK_LANGUAGE.to_string()),
        ("version", HTTP_COMMAND_VERSION.to_string()),
        (
            ProtocolKey::PROTOCOL_TYPE,
            protocol_type.as_str().to_string(),
        ),
        (ProtocolKey::PROTOCOL_VERSION, protocol_version.to_string()),
        (ProtocolKey::PROTOCOL_DESC, "http".to_string()),
    ];
    if let Some(token) = credentials.token() {
        headers.push(("token", token.to_string()));
    }
    headers
}

/// Encode an [`EventMeshMessage`] into form-urlencoded body fields for a
/// publish request.
///
/// Identity fields are NOT included here — they are sent as HTTP headers via
/// [`build_headers`]. Only the message-specific fields (`producergroup`,
/// `topic`, `content`, `ttl`, `bizseqno`, `uniqueid`) go in the body, matching
/// `SendMessageRequestBody` on the Java side.
pub fn encode_publish(msg: EventMeshMessage, producer_group: &str) -> Vec<(String, String)> {
    // Use the same outbound TTL default as the Rust gRPC codec. The Java
    // HTTP SDK leaves an absent TTL blank and relies on Runtime defaulting.
    let ttl = msg.ttl.unwrap_or(i64::from(DEFAULT_MESSAGE_TTL));
    // The runtime's code-header publish processors (MSG_SEND_ASYNC /
    // MSG_SEND_SYNC) require non-blank `bizseqno` and `uniqueid` and reject
    // with EVENTMESH_PROTOCOL_BODY_ERR when either is missing. Mirror the gRPC
    // codec and the Java CloudEventProducer by auto-generating them when the
    // caller did not supply values.
    let mut fields = vec![
        ("producergroup".into(), producer_group.to_owned()),
        ("topic".into(), msg.topic),
        ("content".into(), msg.content),
        ("ttl".into(), ttl.to_string()),
        ("bizseqno".into(), id_or_generate(msg.biz_seq_no)),
        ("uniqueid".into(), id_or_generate(msg.unique_id)),
    ];
    // Only business extensions and explicitly mapped payload metadata enter
    // extFields. Java merges this map after the current request's headers.
    let mut extensions = msg.props;
    extensions.retain(|key, _| !crate::common::metadata::is_reserved_property(key));
    if let Some(content_type) = msg.data_content_type {
        extensions.insert("datacontenttype".into(), content_type);
    }
    if !extensions.is_empty() {
        fields.push((
            "extFields".into(),
            serde_json::to_string(&extensions).unwrap_or_default(),
        ));
    }
    fields
}

// Runtime 1.12 uses cloudevents-json-jackson 3.0.0. Its JSON matcher is
// case-sensitive and only accepts letters in the prefix before "+json".
#[cfg(feature = "cloud_events")]
fn jackson_reads_json(media: &str) -> bool {
    let media = media.split(';').next().unwrap_or_default();
    let Some(("application" | "text", subtype)) = media.split_once('/') else {
        return false;
    };
    subtype == "json"
        || subtype.strip_suffix("+json").is_some_and(|prefix| {
            !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_alphabetic())
        })
}

/// Encode a CloudEvent directly into the HTTP transport envelope.
///
/// The Java Runtime's CloudEvents resolver reads identity from HTTP headers,
/// the producer group from the form, and message metadata from the JSON event.
/// Native-message form fields would supply a second, unused set of IDs and TTL.
#[cfg(feature = "cloud_events")]
pub(crate) fn encode_cloud_event(
    event: cloudevents::Event,
    producer_group: &str,
) -> Result<Vec<(String, String)>> {
    use cloudevents::AttributesReader;

    if event.subject().is_none_or(|topic| topic.trim().is_empty()) {
        return Err(Error::InvalidMessage(
            "CloudEvent subject (topic) must not be blank".into(),
        ));
    }
    let mut event = crate::transport::metadata::outbound_cloud_event(event, |_| false)?;
    if event
        .extension("bizseqno")
        .is_none_or(|value| value.to_string().trim().is_empty())
    {
        let sequence = id_or_generate(
            crate::transport::metadata::cloud_event_sequence(&event, BIZSEQNO_FIRST)
                .map(ToString::to_string),
        );
        event.set_extension("bizseqno", sequence);
    }
    if event
        .extension("uniqueid")
        .is_none_or(|value| value.to_string().trim().is_empty())
    {
        event.set_extension("uniqueid", generate_business_id());
    }
    if event
        .extension("ttl")
        .is_none_or(|value| value.to_string().trim().is_empty())
    {
        event.set_extension("ttl", DEFAULT_MESSAGE_TTL.to_string());
    }
    crate::transport::validation::prepare_structured_event(&mut event)?;
    if let (Some(media), Some(cloudevents::Data::Json(value))) =
        (event.datacontenttype(), event.data())
    {
        if crate::transport::validation::is_json_content_type(media) && !jackson_reads_json(media) {
            // Otherwise Jackson rejects objects and strips the quotes from
            // JSON strings. Let the event version select its Base64 encoding.
            event.set_data_unchecked(cloudevents::Data::Binary(serde_json::to_vec(value)?));
        }
    }
    Ok(vec![
        ("producergroup".into(), producer_group.to_string()),
        ("content".into(), serde_json::to_string(&event)?),
    ])
}

/// Encode subscribe body fields.
pub fn encode_subscribe(
    items: &[Subscription],
    url: &str,
    consumer_group: &str,
) -> Vec<(String, String)> {
    vec![
        ("consumerGroup".into(), consumer_group.to_string()),
        (
            "topic".into(),
            serde_json::to_string(items).unwrap_or_default(),
        ),
        ("url".into(), url.to_string()),
    ]
}

/// Encode unsubscribe body fields.
pub fn encode_unsubscribe(
    topics: &[&str],
    url: &str,
    consumer_group: &str,
) -> Vec<(String, String)> {
    vec![
        ("consumerGroup".into(), consumer_group.to_string()),
        (
            "topic".into(),
            serde_json::to_string(topics).unwrap_or_default(),
        ),
        ("url".into(), url.to_string()),
    ]
}

/// Encode heartbeat body fields.
pub(super) fn encode_heartbeat<'a>(
    topics: impl Iterator<Item = &'a str>,
    url: &str,
    consumer_group: &str,
) -> Vec<(String, String)> {
    use crate::model::HeartbeatItem;

    let entities: Vec<_> = topics.map(|topic| HeartbeatItem { topic, url }).collect();
    vec![
        ("consumerGroup".into(), consumer_group.to_string()),
        ("clientType".into(), "2".into()), // SUB
        (
            "heartbeatEntities".into(),
            serde_json::to_string(&entities).unwrap_or_default(),
        ),
    ]
}

/// Decode a Runtime response object, keeping JSON syntax errors distinct from
/// protocol errors such as a missing or non-integer `retCode`.
pub fn parse_response(body: &str) -> Result<PublishResponse> {
    let message = match serde_json::from_str::<EventMeshRetObj>(body) {
        // Serde also permits positional array input for a struct.
        Ok(obj) if body.trim_start().starts_with('{') => return Ok(obj.into()),
        Ok(_) => "expected a Runtime response object with retCode".into(),
        Err(error) => {
            // A field mismatch can precede a syntax error. Check only syntax
            // on this path, without converting an oversized number again.
            serde_json::from_str::<serde::de::IgnoredAny>(body)?;
            format!("invalid Runtime response: {error}")
        }
    };
    Err(Error::Protocol {
        transport: "http",
        message,
    })
}

/// Form-encode a list of `(key, value)` pairs into a URL-encoded body string.
#[cfg(test)]
pub fn form_encode(fields: &[(String, String)]) -> String {
    serde_urlencoded::to_string(fields).unwrap_or_default()
}

/// Decode a webhook push body (form-urlencoded) into fields.
///
/// Invalid UTF-8 in percent-encoded fields returns [`Error::Protocol`].
pub fn parse_push_body(body: &str) -> Result<PushMessageRequestBody> {
    // serde_urlencoded silently replaces invalid UTF-8. Form separators and
    // '+' are ASCII, so validating the entire decoded byte stream is sufficient.
    percent_encoding::percent_decode_str(body)
        .decode_utf8()
        .map_err(|e| Error::Protocol {
            transport: "http",
            message: format!("invalid UTF-8 in webhook form: {e}"),
        })?;
    serde_urlencoded::from_str(body).map_err(|e| Error::Protocol {
        transport: "http",
        message: format!("form decode error: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Credentials, Identity};

    fn identity() -> Identity {
        Identity::default()
    }

    fn credentials() -> Credentials {
        Credentials::new()
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_rejects_invalid_extension_names() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("event-id")
            .source("urn:test")
            .ty("test")
            .subject("orders")
            .extension("order_id", "42")
            .build()
            .unwrap();
        assert!(matches!(
            encode_cloud_event(event, "group"),
            Err(Error::InvalidMessage(message)) if message.contains("order_id")
        ));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn http_json_uses_base64_only_when_jackson_would_treat_it_as_text() {
        use cloudevents::{AttributesReader, Data, EventBuilder, EventBuilderV03, EventBuilderV10};
        use serde_json::json;

        for (media, binary) in [
            ("application/json", false),
            ("application/problem+json; charset=utf-8", false),
            ("text/json", false),
            ("application/merge-patch+json", true),
            ("application/vnd.api+json", true),
            ("Application/JSON", true),
        ] {
            for value in [json!("42"), json!({"a": 1}), json!(null)] {
                let event = EventBuilderV10::new()
                    .id("event-id")
                    .source("urn:test")
                    .ty("test")
                    .subject("orders")
                    .data(media, value.clone())
                    .build()
                    .unwrap();
                let legacy = EventBuilderV03::from(event.clone()).build().unwrap();
                for original in [event, legacy] {
                    let fields: HashMap<_, _> = encode_cloud_event(original, "group")
                        .unwrap()
                        .into_iter()
                        .collect();
                    let content = &fields["content"];
                    let wire: serde_json::Value = serde_json::from_str(content).unwrap();
                    let encoded = wire.get("data_base64").is_some()
                        || wire["datacontentencoding"] == "base64";
                    assert_eq!(encoded, binary, "{media} {wire}");
                    let decoded = decode_cloud_event(content).unwrap();
                    assert_eq!(decoded.datacontenttype(), Some(media));
                    assert_eq!(decoded.data(), Some(&Data::Json(value.clone())));
                }
            }
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_form_keeps_message_metadata_in_the_event() {
        use cloudevents::{AttributesReader, Data, Event, EventBuilder, EventBuilderV10};

        let mut event = EventBuilderV10::new()
            .id("event-id")
            .source("urn:test")
            .ty("test")
            .subject("orders")
            .data("application/octet-stream", vec![0, 255, 1])
            .build()
            .unwrap();
        event.set_extension("bizseqno", "business-id");
        event.set_extension("uniqueid", "unique-id");
        event.set_extension("ttl", "9000");
        event.set_extension("tenant", "store-a");
        event.set_extension("username", "old-user");
        event.set_extension("rsp0group", "old-group");

        let fields: HashMap<_, _> = encode_cloud_event(event, "destination-group")
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields["producergroup"], "destination-group");
        let decoded: Event = serde_json::from_str(&fields["content"]).unwrap();
        assert_eq!(decoded.subject(), Some("orders"));
        assert_eq!(decoded.data(), Some(&Data::Binary(vec![0, 255, 1])));
        assert_eq!(decoded.datacontenttype(), Some("application/octet-stream"));
        for (key, expected) in [
            ("bizseqno", "business-id"),
            ("uniqueid", "unique-id"),
            ("ttl", "9000"),
            ("tenant", "store-a"),
        ] {
            assert_eq!(decoded.extension(key).unwrap().to_string(), expected);
        }
        assert!(decoded.extension("username").is_none());
        assert!(decoded.extension("rsp0group").is_none());
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_form_defaults_required_metadata_and_rejects_blank_topics() {
        use cloudevents::{Event, EventBuilder, EventBuilderV10};

        let mut event = EventBuilderV10::new()
            .id("event-id")
            .source("urn:test")
            .ty("test")
            .subject("orders")
            .build()
            .unwrap();
        event.set_extension("bizseqno", " ");
        event.set_extension("ttl", "");
        let fields: HashMap<_, _> = encode_cloud_event(event, "group")
            .unwrap()
            .into_iter()
            .collect();
        let decoded: Event = serde_json::from_str(&fields["content"]).unwrap();
        for key in ["bizseqno", "uniqueid"] {
            let value = decoded.extension(key).unwrap().to_string();
            assert_eq!(value.len(), 30);
            assert!(value.chars().all(|character| character.is_ascii_digit()));
        }
        assert_eq!(decoded.extension("ttl").unwrap().to_string(), "4000");

        let blank = EventBuilderV10::new()
            .id("event-id")
            .source("urn:test")
            .ty("test")
            .subject(" ")
            .build()
            .unwrap();
        assert!(matches!(
            encode_cloud_event(blank, "group"),
            Err(Error::InvalidMessage(_))
        ));
    }

    #[test]
    fn encode_publish_round_trip() {
        let msg = EventMeshMessage::new("test-topic", "hello")
            .unwrap()
            .with_biz_seq_no("seq-1");
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let encoded = form_encode(&fields);
        assert!(encoded.contains("topic=test-topic"));
        assert!(encoded.contains("bizseqno=seq-1"));
        // content should be the raw content string, NOT the whole message
        // serialized as JSON (matches the Java SDK's EventMeshMessageProducer).
        assert!(encoded.contains("content=hello"));
        assert!(!encoded.contains("biz_seq_no"));
    }

    #[test]
    fn encode_publish_auto_generates_ids_when_missing() {
        let msg = EventMeshMessage::new("t", "c").unwrap();
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let map: HashMap<String, String> = fields.into_iter().collect();
        let biz = map
            .get("bizseqno")
            .expect("bizseqno should be auto-generated");
        let uid = map
            .get("uniqueid")
            .expect("uniqueid should be auto-generated");
        assert!(!biz.is_empty());
        assert!(!uid.is_empty());
        assert!(biz.chars().all(|c| c.is_ascii_digit()));
        assert!(uid.chars().all(|c| c.is_ascii_digit()));
    }

    #[test]
    fn encode_publish_keeps_caller_supplied_ids() {
        let msg = EventMeshMessage::new("t", "c")
            .unwrap()
            .with_biz_seq_no("my-seq")
            .with_unique_id("my-uid");
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let map: HashMap<String, String> = fields.into_iter().collect();
        assert_eq!(map.get("bizseqno"), Some(&"my-seq".to_string()));
        assert_eq!(map.get("uniqueid"), Some(&"my-uid".to_string()));
    }

    #[test]
    fn encode_publish_keeps_identity_out_of_body() {
        let msg = EventMeshMessage::new("t", "c").unwrap();
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let encoded = form_encode(&fields);
        // Identity must be in headers, not body.
        assert!(!encoded.contains("env="));
        assert!(!encoded.contains("username="));
        assert!(!encoded.contains("passwd="));
        assert!(!encoded.contains("pid="));
    }

    #[test]
    fn encode_publish_includes_ext_fields() {
        let msg = EventMeshMessage::new("t", "c")
            .unwrap()
            .with_property("key1", "val1")
            .unwrap()
            .with_property("key2", "val2")
            .unwrap();
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let map: HashMap<String, String> = fields.into_iter().collect();
        let ext = map.get("extFields").expect("extFields should be present");
        let props: HashMap<String, String> = serde_json::from_str(ext).unwrap();
        assert_eq!(props.get("key1"), Some(&"val1".to_string()));
        assert_eq!(props.get("key2"), Some(&"val2".to_string()));
    }

    #[test]
    fn delivery_timeout_is_never_forwarded_as_a_business_property() {
        let form = form_encode(&[
            ("topic".into(), "orders".into()),
            ("content".into(), "created".into()),
            ("extFields".into(), r#"{"timeout":"2147483648"}"#.into()),
        ]);
        let push = parse_push_body(&form).unwrap();
        let message = push
            .to_message(&HeaderMap::new())
            .unwrap()
            .into_event_mesh()
            .unwrap();
        assert_eq!(message.get_prop("timeout"), None);
        assert_eq!(
            message.delivery_context().unwrap().attribute("timeout"),
            Some("2147483648")
        );
        assert_eq!(message.ttl_millis(), None);
        assert!(!encode_publish(message, "group")
            .iter()
            .any(|(k, _)| k == "extFields"));
    }

    #[test]
    fn encode_publish_filters_reserved_keys_from_ext_fields() {
        let mut msg = EventMeshMessage::new("t", "c")
            .unwrap()
            .with_ttl_millis(7_000)
            .with_biz_seq_no("my-seq")
            .with_unique_id("my-uid")
            .with_property("key1", "val1")
            .unwrap();
        // Exercise the encoder guard against malformed crate-private state.
        msg.props.insert("ttl".into(), "99000".into());
        msg.props.insert("bizseqno".into(), "stale-seq".into());
        msg.props.insert("uniqueid".into(), "stale-uid".into());
        msg.props.insert("topic".into(), "stale-topic".into());
        msg.props.insert("content".into(), "stale-content".into());
        msg.props
            .insert("producergroup".into(), "stale-group".into());
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let map: HashMap<String, String> = fields.into_iter().collect();
        let ext = map.get("extFields").expect("extFields should be present");
        let props: HashMap<String, String> = serde_json::from_str(ext).unwrap();
        // Non-reserved keys survive.
        assert_eq!(props.get("key1"), Some(&"val1".to_string()));
        // Reserved keys are filtered out — they are already emitted as typed
        // form fields and must not reverse-overwrite via extFields.
        assert!(!props.contains_key("ttl"));
        assert!(!props.contains_key("bizseqno"));
        assert!(!props.contains_key("uniqueid"));
        assert!(!props.contains_key("topic"));
        assert!(!props.contains_key("content"));
        assert!(!props.contains_key("producergroup"));
    }

    #[test]
    fn encode_publish_omits_ext_fields_when_all_props_filtered() {
        let mut msg = EventMeshMessage::new("t", "c").unwrap();
        // Exercise the encoder guard against malformed crate-private state.
        msg.props.insert("ttl".into(), "99000".into());
        msg.props.insert("bizseqno".into(), "stale".into());
        let fields = encode_publish(msg, "DefaultProducerGroup");
        // All props were reserved keys → no extFields field should be emitted.
        assert!(!fields.iter().any(|(k, _)| k == "extFields"));
    }

    #[test]
    fn encode_publish_omits_ext_fields_when_empty() {
        let msg = EventMeshMessage::new("t", "c").unwrap();
        let fields = encode_publish(msg, "DefaultProducerGroup");
        assert!(!fields.iter().any(|(k, _)| k == "extFields"));
    }

    #[test]
    fn encode_publish_defaults_ttl_when_unset() {
        // The runtime's SendSyncMessageProcessor rejects a blank TTL with
        // EVENTMESH_PROTOCOL_BODY_ERR, so encode_publish must always emit one.
        let msg = EventMeshMessage::new("t", "c").unwrap();
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let map: HashMap<String, String> = fields.into_iter().collect();
        let ttl = map.get("ttl").expect("ttl should always be present");
        assert_eq!(ttl, &DEFAULT_MESSAGE_TTL.to_string());
    }

    #[test]
    fn encode_publish_keeps_caller_supplied_ttl() {
        let msg = EventMeshMessage::new("t", "c")
            .unwrap()
            .with_ttl_millis(30_000);
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let map: HashMap<String, String> = fields.into_iter().collect();
        assert_eq!(map.get("ttl"), Some(&"30000".to_string()));
    }

    #[test]
    fn encode_publish_ignores_ttl_prop_when_field_unset() {
        // Generic properties never configure native-message TTL.
        let mut msg = EventMeshMessage::new("t", "c").unwrap();
        // Exercise the encoder guard against malformed crate-private state.
        msg.props.insert(ProtocolKey::TTL.into(), "99000".into());
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let map: HashMap<String, String> = fields.into_iter().collect();
        assert_eq!(map.get("ttl"), Some(&DEFAULT_MESSAGE_TTL.to_string()));
    }

    #[test]
    fn encode_publish_typed_ttl_takes_precedence_over_prop() {
        let mut msg = EventMeshMessage::new("t", "c")
            .unwrap()
            .with_ttl_millis(7_000);
        // Exercise the encoder guard against malformed crate-private state.
        msg.props.insert(ProtocolKey::TTL.into(), "99000".into());
        let fields = encode_publish(msg, "DefaultProducerGroup");
        let map: HashMap<String, String> = fields.into_iter().collect();
        assert_eq!(map.get("ttl"), Some(&"7000".to_string()));
    }

    #[test]
    fn build_headers_carries_identity_and_token() {
        let headers = build_headers(
            RequestCode::MSG_SEND_ASYNC,
            EventMeshProtocolType::EventMeshMessage,
            NATIVE_PROTOCOL_VERSION,
            &identity(),
            &Credentials::new().with_token("my-jwt"),
        );
        let header_str: String = headers
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(header_str.contains("env="));
        assert!(header_str.contains("username="));
        assert!(header_str.contains("passwd="));
        assert!(header_str.contains("pid="));
        assert!(header_str.contains("token=my-jwt"));
    }

    #[test]
    fn build_headers_omits_token_when_unset() {
        let headers = build_headers(
            RequestCode::MSG_SEND_ASYNC,
            EventMeshProtocolType::EventMeshMessage,
            NATIVE_PROTOCOL_VERSION,
            &identity(),
            &credentials(),
        );
        assert!(!headers.iter().any(|(k, _)| *k == "token"));
    }

    #[test]
    fn parse_response_success() {
        let body = r#"{"retCode":0,"retMsg":"success","resTime":42}"#;
        let resp = parse_response(body).unwrap();
        assert!(resp.is_success());
        assert_eq!(resp.time, Some(42));
    }

    #[test]
    fn callback_credentials_are_removed_from_body_and_headers() {
        let form = serde_urlencoded::to_string([
            ("topic", "orders"),
            ("content", "hello"),
            (
                "extFields",
                r#"{"passwd":"secret","tenant":"sales","wait":"500"}"#,
            ),
        ])
        .unwrap();
        let mut headers = http::HeaderMap::new();
        headers.insert("token", "secret".parse().unwrap());
        let message = parse_push_body(&form)
            .unwrap()
            .to_message(&headers)
            .unwrap()
            .into_event_mesh()
            .unwrap();
        let context = message.delivery_context().unwrap();
        for key in ["passwd", "token"] {
            assert_eq!(context.attribute(key), None);
            assert_eq!(message.get_prop(key), None);
        }
        assert_eq!(context.attribute("wait"), None);
        assert_eq!(message.get_prop("wait"), Some("500"));
        assert_eq!(message.get_prop("tenant"), Some("sales"));
    }

    #[test]
    fn native_webhook_sequence_prefers_form_then_http_extension_then_grpc_alias() {
        for (form, biz, seq, expected) in [
            ("form", "http", "grpc", Some("form")),
            (" ", "http", "grpc", Some("http")),
            ("", " ", "grpc", Some("grpc")),
            ("", "", " ", None),
        ] {
            let ext = serde_json::json!({"bizseqno":biz, "seqnum":seq}).to_string();
            let body = serde_urlencoded::to_string([
                ("topic", "orders"),
                ("content", "payload"),
                ("bizseqno", form),
                ("extFields", &ext),
            ])
            .unwrap();
            let message = parse_push_body(&body)
                .unwrap()
                .to_event_mesh_message()
                .unwrap();
            assert_eq!(message.biz_seq_no(), expected);
            assert!(message.properties().is_empty());
        }
    }

    #[test]
    fn parse_response_requires_an_explicit_signed_integer_ret_code() {
        for body in [
            "{}",
            "[0]",
            r#"{"retMsg":"oops"}"#,
            r#"{"retCode":null}"#,
            r#"{"retCode":"0"}"#,
            r#"{"retCode":true}"#,
            r#"{"retCode":0.0}"#,
            r#"{"retCode":0,"retCode":1}"#,
            r#"{"retCode":2147483648}"#,
            r#"{"retCode":-2147483649}"#,
            r#"{"retCode":999999999999999999999}"#,
            r#"{"retCode":1e400}"#,
        ] {
            assert!(
                matches!(
                    parse_response(body),
                    Err(Error::Protocol {
                        transport: "http",
                        ..
                    })
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn parse_response_preserves_json_syntax_errors() {
        for body in ["", "{", r#"{"retCode":"0""#, r#"{"retCode":0}!"#] {
            assert!(
                matches!(parse_response(body), Err(Error::Codec(_))),
                "{body}"
            );
        }
    }

    #[test]
    fn parse_response_preserves_nonzero_server_codes() {
        for code in [i32::MIN, 15, i32::MAX] {
            let body = serde_json::json!({"retCode":code, "retMsg":"rejected"}).to_string();
            let response = parse_response(&body).unwrap();
            assert!(matches!(
                response.ensure_success("fallback"),
                Err(Error::Server { code: actual, message }) if actual == code && message == "rejected"
            ));
        }
    }

    #[test]
    fn parse_push_body_form_urlencoded() {
        let body = "content=hello&topic=test-topic&bizseqno=seq1";
        let parsed = parse_push_body(body).unwrap();
        assert_eq!(parsed.content, "hello");
        assert_eq!(parsed.topic.as_deref(), Some("test-topic"));
    }

    #[test]
    fn webhook_form_rejects_invalid_utf8_but_accepts_literal_replacement_characters() {
        for body in [
            "topic=t&content=orders%FF",
            "topic=t%E2%82&content=orders",
            "topic=t&content=orders&extFields=%7B%22k%22%3A%22%80%22%7D",
        ] {
            assert!(matches!(parse_push_body(body), Err(Error::Protocol { .. })));
        }
        let push = parse_push_body("topic=t&content=%E4%B8%AD+%EF%BF%BD%2B\u{fffd}").unwrap();
        assert_eq!(push.content, "中 \u{fffd}+\u{fffd}");
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn structured_webhook_preserves_json_sequence_text_for_both_versions() {
        use cloudevents::{AttributesReader, Data};

        let sequence = "\x1e1\n\x1e2\n";
        for version in ["0.3", "1.0"] {
            for media in [
                "application/json-seq",
                "application/json-seq; charset=utf-8",
            ] {
                let content = serde_json::json!({
                    "specversion": version, "id": "1", "type": "created", "source": "urn:orders",
                    "datacontenttype": media, "data": sequence,
                });
                let event = decode_cloud_event(&content.to_string()).unwrap();
                assert_eq!(event.datacontenttype(), Some(media));
                let data = event.data().unwrap();
                assert!(matches!(data, Data::String(_)), "{data:?}");
                assert_eq!(
                    Vec::<u8>::try_from(data.clone()).unwrap(),
                    sequence.as_bytes()
                );
            }
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn structured_webhook_keeps_non_json_base64_binary_for_both_versions() {
        use cloudevents::{AttributesReader, Data};

        for version in ["0.3", "1.0"] {
            for (media, encoded, bytes) in [
                (None, "AP8=", &[0, 255][..]),
                (None, "IHsiYSI6MX0g", &br#" {"a":1} "#[..]),
                (Some("application/json-seq"), "HjEK", &b"\x1e1\n"[..]),
                (
                    Some("application/json-seq; charset=utf-8"),
                    "MQ==",
                    &b"1"[..],
                ),
            ] {
                let mut content = serde_json::json!({
                    "specversion": version, "id": "1", "type": "created", "source": "urn:orders",
                    "subject": "orders",
                });
                if let Some(media) = media {
                    content["datacontenttype"] = media.into();
                }
                if version == "0.3" {
                    content["datacontentencoding"] = "base64".into();
                    content["data"] = encoded.into();
                } else {
                    content["data_base64"] = encoded.into();
                }
                let form = form_encode(&[
                    ("content".into(), content.to_string()),
                    (
                        "extFields".into(),
                        r#"{"protocoltype":"cloudevents"}"#.into(),
                    ),
                ]);
                let message = parse_push_body(&form)
                    .unwrap()
                    .to_message(&HeaderMap::new())
                    .unwrap();
                let Message::CloudEvent(event) = message else {
                    panic!("expected a structured CloudEvent");
                };
                assert_eq!(event.datacontenttype(), media);
                assert_eq!(event.data(), Some(&Data::Binary(bytes.to_vec())));
            }
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn structured_webhook_preserves_json_values_and_parameterized_media_types() {
        use cloudevents::{AttributesReader, Data};
        use serde_json::json;

        for version in ["0.3", "1.0"] {
            for (media, data) in [
                ("application/problem+json; charset=utf-8", json!({"x": 1})),
                ("Application/Problem+JSON; charset=UTF-8", json!("text")),
            ] {
                let content = json!({
                    "specversion": version, "id": "1", "type": "issue", "source": "urn:orders",
                    "token": "old-token", "passwd": "old-secret",
                    "datacontenttype": media, "data": data,
                });
                let form = form_encode(&[
                    ("content".into(), content.to_string()),
                    (
                        "extFields".into(),
                        r#"{"protocoltype":"cloudevents"}"#.into(),
                    ),
                ]);
                let message = parse_push_body(&form)
                    .unwrap()
                    .to_message(&HeaderMap::new())
                    .unwrap();
                let Message::CloudEvent(event) = message else {
                    panic!("expected a structured CloudEvent");
                };
                assert_eq!(event.specversion().to_string(), version);
                assert!(event.extension("token").is_none());
                assert!(event.extension("passwd").is_none());
                assert_eq!(event.datacontenttype(), Some(media));
                assert_eq!(event.data(), Some(&Data::Json(data)));
            }
        }
    }

    #[test]
    fn native_webhook_keeps_runtime_headers_separate_from_business_properties() {
        let form = form_encode(&[
            ("topic".into(), "orders".into()),
            ("content".into(), "created".into()),
            (
                "extFields".into(),
                r#"{"eventmeshcluster":"business"}"#.into(),
            ),
        ]);
        let instance = [
            ("eventmeshcluster", "cluster-a"),
            ("eventmeship", "10.0.0.7"),
            ("eventmeshenv", "prod"),
            ("eventmeshidc", "west"),
        ];
        let mut headers = HeaderMap::new();
        for (key, value) in instance {
            headers.insert(key, value.parse().unwrap());
        }
        let message = parse_push_body(&form)
            .unwrap()
            .to_message(&headers)
            .unwrap();
        let native = message.as_event_mesh().unwrap();
        let context = native.delivery_context().unwrap();
        for (key, value) in instance {
            assert_eq!(context.attribute(key), Some(value));
        }
        assert_eq!(native.properties().len(), 1);
        assert_eq!(native.get_prop("eventmeshcluster"), Some("business"));
    }

    #[test]
    fn push_body_to_message_with_json_content() {
        // The Runtime puts the *business payload* in `content`, not a
        // serialized EventMeshMessage.  A JSON payload that happens to
        // contain a `create_time` field must NOT be misinterpreted as a
        // full EventMeshMessage — it must be preserved verbatim and the
        // form-level metadata (topic, bizseqno, extFields) must be applied.
        let business_json = r#"{"create_time":123,"order_id":"x"}"#;
        let body = form_encode(&[
            ("content".to_string(), business_json.to_string()),
            ("topic".to_string(), "test-topic".to_string()),
            ("bizseqno".to_string(), "seq-1".to_string()),
        ]);
        let parsed = parse_push_body(&body).unwrap();
        let msg = parsed.to_event_mesh_message().unwrap();
        assert_eq!(msg.content(), business_json);
        assert_eq!(msg.topic(), "test-topic");
        assert_eq!(msg.biz_seq_no.as_deref(), Some("seq-1"));
    }

    #[test]
    fn native_webhook_does_not_infer_missing_payload_type_from_form_headers() {
        let body = form_encode(&[
            ("content".into(), "hello".into()),
            ("topic".into(), "orders".into()),
            (
                "extFields".into(),
                r#"{"tenant":"acme","protocoldesc":"http"}"#.into(),
            ),
        ]);
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            "application/x-www-form-urlencoded".parse().unwrap(),
        );
        let message = parse_push_body(&body)
            .unwrap()
            .to_message(&headers)
            .unwrap();
        let native = message.as_event_mesh().unwrap();
        assert_eq!(native.get_prop("tenant"), Some("acme"));
        assert_eq!(native.data_content_type(), None);
    }

    #[test]
    fn push_body_preserves_empty_content_and_transport_specific_ttl() {
        let body = form_encode(&[
            ("content".to_string(), String::new()),
            ("topic".to_string(), "test-topic".to_string()),
            (
                "extFields".to_string(),
                r#"{"ttl":"2147483648","custom":"value"}"#.to_string(),
            ),
        ]);
        let msg = parse_push_body(&body)
            .and_then(|body| body.to_event_mesh_message())
            .unwrap();
        assert_eq!(msg.content(), "");
        assert_eq!(msg.ttl_millis(), Some(2_147_483_648));
        assert_eq!(msg.get_prop(ProtocolKey::TTL), None);
        assert_eq!(msg.get_prop("custom"), Some("value"));
    }

    #[test]
    fn push_body_decodes_ext_fields_camel_case() {
        // The runtime sends extFields (camelCase) as a JSON-encoded map string.
        let props_json = r#"{"prop1":"val1","prop2":"val2"}"#;
        let body = form_encode(&[
            ("content".to_string(), "hello".to_string()),
            ("topic".to_string(), "orders".to_string()),
            ("extFields".to_string(), props_json.to_string()),
        ]);
        let parsed = parse_push_body(&body).unwrap();
        assert_eq!(parsed.extfields.as_deref(), Some(props_json));
        let msg = parsed.to_event_mesh_message().unwrap();
        assert_eq!(msg.get_prop("prop1"), Some("val1"));
        assert_eq!(msg.get_prop("prop2"), Some("val2"));
    }

    #[test]
    fn push_body_without_ext_fields() {
        let body = "content=hello&topic=t";
        let parsed = parse_push_body(body).unwrap();
        assert!(parsed.extfields.is_none());
        let msg = parsed.to_event_mesh_message().unwrap();
        assert!(msg.props.is_empty());
    }

    #[test]
    fn push_body_invalid_ext_fields_returns_error() {
        let body = form_encode(&[
            ("content".to_string(), "hello".to_string()),
            ("extFields".to_string(), "not valid json".to_string()),
        ]);
        let parsed = parse_push_body(&body).unwrap();
        assert!(parsed.to_event_mesh_message().is_err());
    }

    #[test]
    fn form_encode_special_chars() {
        let fields = vec![("key".to_string(), "val ue".to_string())];
        let encoded = form_encode(&fields);
        // serde_urlencoded encodes spaces as '+'.
        assert!(encoded.contains("key=val+ue"));
    }
}
