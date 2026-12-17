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
mod tests;
