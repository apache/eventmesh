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

//! Conversions between user-facing message types and the CloudEvents protobuf
//! wire format.
//!
//! All helpers here are free functions (mirroring the style of
//! [`crate::transport::http::codec`]). Encoding goes user message →
//! `PbCloudEvent`; decoding goes `PbCloudEvent` → user type.

use std::collections::HashMap;

#[cfg(feature = "cloud_events")]
use cloudevents::event::SpecVersion;
use prost::Message as _;
use prost_types::Any as PbAny;

use crate::common::constants::{DataContentType, DEFAULT_MESSAGE_TTL, SDK_STREAM_URL};
use crate::common::{ProtocolKey, RandomStringUtils};
use crate::config::GrpcConfig;
use crate::error::{Error, Result};
use crate::message::Message;
use crate::model::{EventMeshMessage, EventMeshProtocolType, PublishResponse};
use crate::proto_gen::{
    attr_as_str, attr_int, attr_str, PbAttr, PbCloudEvent, PbCloudEventAttributeValue, PbData,
};
use crate::subscription::Subscription;
use crate::transport::metadata::{id_or_generate, SEQNUM_FIRST};
#[cfg(feature = "cloud_events")]
use crate::transport::validation::{integer_extension, is_json_content_type, json_document};

/// The CloudEvent `type` for EventMesh-internal events.
const CLOUD_EVENT_TYPE: &str = "org.apache.eventmesh";
/// Default CloudEvent `source` (URI-reference `/`).
const DEFAULT_SOURCE: &str = "/";
const DEFAULT_SPEC_VERSION: &str = "1.0";

/// Does this content-type imply text data on the wire?
pub(crate) fn is_text_content(content_type: &str) -> bool {
    content_type.starts_with("text/")
        || content_type == DataContentType::JSON
        || content_type == DataContentType::XML
        || content_type.ends_with("+json")
        || content_type.ends_with("+xml")
}

/// Does this content-type imply protobuf data on the wire?
pub(crate) fn is_proto_content(content_type: &str) -> bool {
    content_type == DataContentType::PROTOBUF
}

/// Build the common identity attributes (`env/idc/ip/pid/sys/language/...`)
/// that every request must carry.
pub(crate) fn common_attributes(
    config: &GrpcConfig,
    protocol_type: EventMeshProtocolType,
    version: &str,
) -> HashMap<String, PbCloudEventAttributeValue> {
    let identity = config.identity();
    let credentials = config.credentials();
    let mut m = HashMap::with_capacity(16);
    m.insert(ProtocolKey::ENV.into(), attr_str(identity.env()));
    m.insert(ProtocolKey::IDC.into(), attr_str(identity.idc()));
    m.insert(ProtocolKey::IP.into(), attr_str(identity.ip()));
    m.insert(ProtocolKey::PID.into(), attr_str(identity.process_id()));
    m.insert(ProtocolKey::SYS.into(), attr_str(identity.system()));
    m.insert(ProtocolKey::LANGUAGE.into(), attr_str(identity.language()));
    m.insert(
        ProtocolKey::USERNAME.into(),
        attr_str(credentials.username()),
    );
    m.insert(ProtocolKey::PASSWD.into(), attr_str(credentials.password()));
    m.insert(
        ProtocolKey::PROTOCOL_TYPE.into(),
        attr_str(protocol_type.as_str()),
    );
    m.insert(ProtocolKey::PROTOCOL_VERSION.into(), attr_str(version));
    m
}

/// Build the subscription CloudEvent (carries the `Subscription` JSON
/// list in `text_data`, plus the optional webhook `url`).
pub(crate) fn build_subscription_event(
    config: &GrpcConfig,
    consumer_group: &str,
    protocol_type: EventMeshProtocolType,
    url: Option<&str>,
    items: &[Subscription],
) -> Result<PbCloudEvent> {
    if items.is_empty() {
        return Err(Error::InvalidArgument(
            "subscription items must not be empty".into(),
        ));
    }
    let mut attrs = common_attributes(config, protocol_type, DEFAULT_SPEC_VERSION);
    attrs.insert(ProtocolKey::CONSUMERGROUP.into(), attr_str(consumer_group));
    attrs.insert(
        ProtocolKey::DATA_CONTENT_TYPE.into(),
        attr_str(DataContentType::JSON),
    );
    if let Some(u) = url {
        let trimmed = u.trim();
        if !trimmed.is_empty() {
            attrs.insert(ProtocolKey::URL.into(), attr_str(trimmed));
        }
    }
    let text = serde_json::to_string(items)?;
    Ok(base_event(attrs, Some(PbData::TextData(text))))
}

/// Convert an [`EventMeshMessage`] into a wire CloudEvent for native operations
/// and replies. Producer-only validation belongs at the publishing operation.
pub(crate) fn from_event_mesh_message(
    message: EventMeshMessage,
    config: &GrpcConfig,
    producer_group: &str,
) -> Result<PbCloudEvent> {
    let protocol_type = EventMeshProtocolType::EventMeshMessage;
    let mut attrs = common_attributes(config, protocol_type, DEFAULT_SPEC_VERSION);

    let ttl = message
        .ttl
        .map(|t| t.to_string())
        .unwrap_or_else(|| DEFAULT_MESSAGE_TTL.to_string());
    let seq_num = id_or_generate(message.biz_seq_no());
    let unique_id = id_or_generate(message.unique_id());

    attrs.insert(ProtocolKey::TTL.into(), attr_str(ttl));
    attrs.insert(ProtocolKey::SEQ_NUM.into(), attr_str(seq_num));
    attrs.insert(ProtocolKey::UNIQUE_ID.into(), attr_str(unique_id));
    attrs.insert(ProtocolKey::PRODUCERGROUP.into(), attr_str(producer_group));
    attrs.insert(
        ProtocolKey::PROTOCOL_DESC.into(),
        attr_str(ProtocolKey::PROTOCOL_DESC_GRPC_CLOUD_EVENT),
    );

    attrs.insert(ProtocolKey::SUBJECT.into(), attr_str(message.topic));

    // Resolve the dedicated payload content type (default text/plain).
    let data_content_type = message
        .data_content_type
        .unwrap_or_else(|| DataContentType::TEXT_PLAIN.to_owned());

    // Rebuild transport metadata from this client. Never inherit a previous
    // sender's credentials when forwarding a received message.
    for (k, v) in message.props {
        if !crate::common::metadata::is_reserved_property(&k) {
            crate::transport::validate_extension_name(&k)?;
            attrs.entry(k).or_insert_with(|| attr_str(v));
        }
    }

    let data = match message.content {
        content if is_text_content(&data_content_type) => Some(PbData::TextData(content)),
        content if is_proto_content(&data_content_type) => {
            // The Java producer also parses the complete serialized Any.
            // Java SDK 1.12's native consumer reads only text_data.
            let any = PbAny::decode(content.as_bytes()).map_err(|e| Error::Protocol {
                transport: "grpc",
                message: format!(
                    "failed to decode application/protobuf content as google.protobuf.Any: {e}"
                ),
            })?;
            Some(PbData::ProtoData(any))
        }
        content => Some(PbData::BinaryData(content.into_bytes())),
    };
    attrs.insert(
        ProtocolKey::DATA_CONTENT_TYPE.into(),
        attr_str(data_content_type),
    );

    Ok(base_event(attrs, data))
}

/// Both stream deliveries and unary replies carry their own dialect.
pub(super) fn decode_message(event: PbCloudEvent, _json_text_fallback: bool) -> Result<Message> {
    let protocol_type = event
        .attributes
        .get(ProtocolKey::PROTOCOL_TYPE)
        .map(attr_as_str)
        .unwrap_or_default();
    if protocol_type == EventMeshProtocolType::CloudEvents.as_str() {
        #[cfg(feature = "cloud_events")]
        return to_cloudevent(event, _json_text_fallback).map(Message::CloudEvent);

        #[cfg(not(feature = "cloud_events"))]
        return Err(Error::Unsupported(
            "received a CloudEvent without the 'cloud_events' feature enabled".into(),
        ));
    }
    if !protocol_type.is_empty()
        && protocol_type != EventMeshProtocolType::EventMeshMessage.as_str()
    {
        return Err(Error::Protocol {
            transport: "grpc",
            message: format!("unsupported protocoltype {protocol_type:?}"),
        });
    }
    to_event_mesh_message(event).map(Message::EventMesh)
}

fn has_delivery_id(event: &PbCloudEvent) -> bool {
    !get_seq_num(event).is_empty() || !get_unique_id(event).is_empty()
}

fn is_subscription_reply(event: &PbCloudEvent) -> bool {
    matches!(
        event.attributes.get(ProtocolKey::SUB_MESSAGE_TYPE).and_then(|v| v.attr.as_ref()),
        Some(PbAttr::CeString(value)) if value == ProtocolKey::SUBSCRIPTION_REPLY
    )
}

/// On the unary RPC a marked reply comes from the responder. Runtime errors
/// are standalone responses or echo our original, unmarked request. The same
/// marker has a different meaning on the responder's subscription stream.
pub(super) fn decode_request_reply(event: PbCloudEvent) -> Result<Message> {
    if event
        .attributes
        .contains_key(ProtocolKey::GRPC_RESPONSE_CODE)
        && !(is_subscription_reply(&event) && has_delivery_id(&event))
    {
        to_response(&event).ensure_success("request/reply failed")?;
    }
    decode_message(event, false)
}

/// A subscription response has no delivery IDs. A rejected reply echoes
/// both its original IDs and the reply marker, with a Runtime status added.
/// An ordinary delivery can have an extension named `statuscode` on its own.
pub(super) fn decode_stream_frame(
    event: PbCloudEvent,
    json_text_fallback: bool,
) -> Result<Option<Message>> {
    let has_status = event
        .attributes
        .contains_key(ProtocolKey::GRPC_RESPONSE_CODE);
    let reply_response = has_status && is_subscription_reply(&event);
    if has_delivery_id(&event) && !reply_response {
        return decode_message(event, json_text_fallback).map(Some);
    }
    to_response(&event).ensure_success(if reply_response {
        "stream reply rejected"
    } else {
        "stream subscription rejected"
    })?;
    Ok(None)
}

/// Decode a delivered CloudEvent back into an [`EventMeshMessage`].
pub(crate) fn to_event_mesh_message(cloud_event: PbCloudEvent) -> Result<EventMeshMessage> {
    let topic = get_subject(&cloud_event);
    let content = get_text_data(cloud_event.data)?;
    let props = cloud_event
        .attributes
        .into_iter()
        .map(|(key, value)| {
            let text = match value.attr {
                Some(PbAttr::CeString(s) | PbAttr::CeUri(s) | PbAttr::CeUriRef(s)) => s,
                _ => attr_as_str(&value),
            };
            (key, text)
        })
        .collect();
    crate::transport::decode_native_message(
        EventMeshMessage::new(topic, content)?,
        props,
        SEQNUM_FIRST,
    )
}

/// Extract the broker [`PublishResponse`] (status_code / message / time).
pub(crate) fn to_response(cloud_event: &PbCloudEvent) -> PublishResponse {
    let code = cloud_event
        .attributes
        .get(ProtocolKey::GRPC_RESPONSE_CODE)
        .and_then(|v| v.attr.as_ref())
        .and_then(|a| match a {
            PbAttr::CeString(s) => s.parse::<i64>().ok(),
            PbAttr::CeInteger(i) => Some(*i as i64),
            _ => None,
        });
    let message = cloud_event
        .attributes
        .get(ProtocolKey::GRPC_RESPONSE_MESSAGE)
        .map(attr_as_str)
        .filter(|s| !s.is_empty());
    let time = cloud_event
        .attributes
        .get(ProtocolKey::GRPC_RESPONSE_TIME)
        .and_then(|v| match v.attr.as_ref()? {
            PbAttr::CeTimestamp(ts) if (0..1_000_000_000).contains(&ts.nanos) => ts
                .seconds
                .checked_mul(1_000)?
                .checked_add(i64::from(ts.nanos / 1_000_000)),
            PbAttr::CeString(s) => s.parse().ok(),
            PbAttr::CeInteger(i) => Some(i64::from(*i)),
            _ => None,
        });
    PublishResponse::new("grpc", code, message, time)
}

pub(crate) fn get_seq_num(cloud_event: &PbCloudEvent) -> String {
    cloud_event
        .attributes
        .get(ProtocolKey::SEQ_NUM)
        .map(attr_as_str)
        .unwrap_or_default()
}

pub(crate) fn get_unique_id(cloud_event: &PbCloudEvent) -> String {
    cloud_event
        .attributes
        .get(ProtocolKey::UNIQUE_ID)
        .map(attr_as_str)
        .unwrap_or_default()
}

pub(crate) fn get_subject(cloud_event: &PbCloudEvent) -> String {
    // Only read the `subject` attribute — do NOT fall back to `source`.
    // Internally-built events set `source` to the default "/", so a fallback
    // would yield a topic of "/" instead of an empty topic. This mirrors
    // EventMeshCloudEventUtils.getSubject in the Java SDK.
    cloud_event
        .attributes
        .get(ProtocolKey::SUBJECT)
        .map(attr_as_str)
        .unwrap_or_default()
}

pub(super) fn get_text_data(data: Option<PbData>) -> Result<String> {
    let bytes = match data {
        Some(PbData::TextData(s)) => return Ok(s),
        Some(PbData::BinaryData(b)) => b,
        Some(PbData::ProtoData(any)) => any.encode_to_vec(),
        None => return Ok(String::new()),
    };
    String::from_utf8(bytes).map_err(|_| {
        Error::InvalidMessage(
            "native gRPC payload must be UTF-8; use CloudEvents for binary data".into(),
        )
    })
}

/// Assemble a base CloudEvent with a fresh id and the common envelope
/// fields.
fn base_event(
    attributes: HashMap<String, PbCloudEventAttributeValue>,
    data: Option<PbData>,
) -> PbCloudEvent {
    PbCloudEvent {
        id: RandomStringUtils::generate_uuid(),
        source: DEFAULT_SOURCE.into(),
        spec_version: DEFAULT_SPEC_VERSION.into(),
        r#type: CLOUD_EVENT_TYPE.into(),
        attributes,
        data,
    }
}

/// Mark a CloudEvent as a subscription reply (sent back over the stream).
///
/// Tags the message with `SUB_MESSAGE_TYPE = SUBSCRIPTION_REPLY`, preserving
/// the reply's declared content type and matching data variant. Unlike the
/// Java SDK, this does not relabel arbitrary text or binary payloads as JSON.
///
/// The reply's data is left intact: EventMesh's `ReplyMessageProcessor`
/// runs `ServiceUtils.validateCloudEventData`, which for text content
/// requires a non-empty `textData` — clearing the data here would make the
/// reply fail validation and never reach `producer.reply()`, breaking
/// request/reply.
pub(crate) fn mark_as_reply(cloud_event: &mut PbCloudEvent) {
    cloud_event.attributes.insert(
        ProtocolKey::SUB_MESSAGE_TYPE.into(),
        attr_str(ProtocolKey::SUBSCRIPTION_REPLY),
    );
}

pub(super) fn schema_key(version: &str) -> &'static str {
    match version {
        "0.3" => ProtocolKey::SCHEMA_URL,
        _ => ProtocolKey::DATA_SCHEMA,
    }
}

/// (Optional) CloudEvents interop: convert a native [`cloudevents::Event`]
/// to the wire CloudEvent.
#[cfg(feature = "cloud_events")]
pub(crate) fn from_cloudevent(
    mut event: cloudevents::Event,
    config: &GrpcConfig,
    producer_group: &str,
) -> Result<PbCloudEvent> {
    use cloudevents::AttributesReader;

    crate::transport::validation::validate_cloud_event_source(&event)?;
    let protocol_type = EventMeshProtocolType::CloudEvents;
    let version = event.specversion();
    let mut attrs = common_attributes(config, protocol_type, version.as_str());

    let ttl = event
        .extension(ProtocolKey::TTL)
        .map(|v| v.to_string())
        .unwrap_or_else(|| DEFAULT_MESSAGE_TTL.to_string());
    let seq_num = id_or_generate(crate::transport::metadata::cloud_event_sequence(
        &event,
        SEQNUM_FIRST,
    ));
    // UNIQUE_ID: preserve an existing extension, otherwise generate one.
    // Do NOT clobber it with the CE id — the CE id travels in the top-level
    // `id` field (see below) and cross-language consumers dedup on that.
    let unique_id = id_or_generate(event.extension(ProtocolKey::UNIQUE_ID));

    attrs.insert(ProtocolKey::TTL.into(), attr_str(ttl));
    attrs.insert(ProtocolKey::SEQ_NUM.into(), attr_str(seq_num));
    attrs.insert(ProtocolKey::UNIQUE_ID.into(), attr_str(unique_id));
    attrs.insert(ProtocolKey::PRODUCERGROUP.into(), attr_str(producer_group));
    attrs.insert(
        ProtocolKey::PROTOCOL_DESC.into(),
        attr_str(ProtocolKey::PROTOCOL_DESC_GRPC_CLOUD_EVENT),
    );
    if let Some(subject) = event.subject() {
        attrs.insert(ProtocolKey::SUBJECT.into(), attr_str(subject));
    }
    // Java ProtoSupport selects binary_data when no media type is declared.
    let (declared_type, schema, data) = event.take_data();
    let content_type = declared_type.as_deref().or(match &data {
        Some(cloudevents::Data::Binary(_)) => None,
        Some(cloudevents::Data::Json(_)) => Some(DataContentType::JSON),
        _ => Some(DataContentType::TEXT_PLAIN),
    });
    if let Some(dct) = content_type {
        attrs.insert(ProtocolKey::DATA_CONTENT_TYPE.into(), attr_str(dct));
    }
    // Preserve standard CE attributes the previous code dropped.
    if let Some(t) = event.time() {
        attrs.insert(
            ProtocolKey::TIME.into(),
            PbCloudEventAttributeValue {
                attr: Some(PbAttr::CeTimestamp(prost_types::Timestamp {
                    seconds: t.timestamp(),
                    nanos: t.timestamp_subsec_nanos() as i32,
                })),
            },
        );
    }
    if let Some(ds) = schema {
        attrs.insert(
            schema_key(version.as_str()).into(),
            PbCloudEventAttributeValue {
                attr: Some(PbAttr::CeUri(ds.to_string())),
            },
        );
    }
    // Preserve typed extension values (Boolean / Integer) instead of
    // stringifying everything.
    use crate::common::metadata::{classify, WireAttribute};
    for (k, v) in event.iter_extensions() {
        crate::transport::validation::validate_cloud_event_extension(&event, k)?;
        if attrs.contains_key(k)
            || classify(k) != WireAttribute::Other
            || crate::transport::metadata::is_blank_sequence(k, v)
        {
            continue;
        }
        let attr = match v {
            cloudevents::event::ExtensionValue::String(s) => attr_str(s),
            cloudevents::event::ExtensionValue::Boolean(b) => PbCloudEventAttributeValue {
                attr: Some(PbAttr::CeBoolean(*b)),
            },
            cloudevents::event::ExtensionValue::Integer(i) => PbCloudEventAttributeValue {
                attr: Some(PbAttr::CeInteger(integer_extension(k, *i)?)),
            },
        };
        attrs.insert(k.to_string(), attr);
    }

    // The Runtime chooses which protobuf oneof field to validate from the
    // declared content type, independently of the Rust CloudEvents data enum.
    // In particular, UTF-8 bytes may contain text/JSON, and application/protobuf
    // carries a complete serialized Any rather than its value bytes alone.
    let data = data
        .map(|data| encode_cloud_event_data(data, content_type.unwrap_or_default()))
        .transpose()?;

    Ok(PbCloudEvent {
        id: event.id().to_string(),
        source: event.source().to_string(),
        spec_version: version.to_string(),
        r#type: event.ty().to_string(),
        attributes: attrs,
        data,
    })
}

#[cfg(feature = "cloud_events")]
fn encode_cloud_event_data(data: cloudevents::Data, content_type: &str) -> Result<PbData> {
    let is_json = matches!(data, cloudevents::Data::Json(_));
    let bytes = match data {
        cloudevents::Data::String(text) => text.into_bytes(),
        cloudevents::Data::Binary(bytes) => bytes,
        cloudevents::Data::Json(value) => serde_json::to_vec(&value)?,
    };
    // Java routes parameterized JSON through binary_data. Validate the
    // declared document independently of its protobuf field and any inbound
    // fallback for mislabeled Java replies.
    if !is_json && is_json_content_type(content_type) {
        json_document(&bytes, content_type)?;
    }
    if is_text_content(content_type) {
        let text = String::from_utf8(bytes).map_err(|_| {
            Error::InvalidMessage(format!(
                "CloudEvent data for {content_type:?} must contain valid UTF-8"
            ))
        })?;
        Ok(PbData::TextData(text))
    } else if is_proto_content(content_type) {
        PbAny::decode(bytes.as_slice())
            .map(PbData::ProtoData)
            .map_err(|error| {
                Error::InvalidMessage(format!(
                    "CloudEvent application/protobuf data must be a serialized google.protobuf.Any: {error}"
                ))
            })
    } else {
        Ok(PbData::BinaryData(bytes))
    }
}

/// (Optional) CloudEvents interop: convert the wire CloudEvent back into a
/// native [`cloudevents::Event`].
#[cfg(feature = "cloud_events")]
pub(crate) fn to_cloudevent(
    cloud_event: PbCloudEvent,
    json_text_fallback: bool,
) -> Result<cloudevents::Event> {
    use cloudevents::{Data, EventBuilder, EventBuilderV03, EventBuilderV10};

    let version = SpecVersion::try_from(cloud_event.spec_version.as_str()).map_err(|_| {
        Error::Unsupported(format!(
            "unsupported gRPC CloudEvents version {:?}",
            cloud_event.spec_version
        ))
    })?;
    let topic = get_subject(&cloud_event);
    let content_type = cloud_event
        .attributes
        .get(ProtocolKey::DATA_CONTENT_TYPE)
        .map(attr_as_str)
        .filter(|s| !s.is_empty());
    // Java SubStreamHandler relabels even plain-text replies as JSON. Keep
    // the declared type and original text if parsing that reply fails.
    let allow_reply_text = content_type.as_deref() == Some(DataContentType::JSON)
        && is_subscription_reply(&cloud_event)
        && has_delivery_id(&cloud_event);
    // Use the protobuf `id` field (the standard CE id) rather than the
    // EventMesh-specific UNIQUE_ID extension, so cross-language consumers
    // can dedup and correlate correctly.
    let ce_id = if cloud_event.id.is_empty() {
        get_unique_id(&cloud_event)
    } else {
        cloud_event.id
    };
    let source = if cloud_event.source.is_empty() {
        DEFAULT_SOURCE.to_string()
    } else {
        cloud_event.source
    };
    let ty = if cloud_event.r#type.is_empty() {
        ProtocolKey::CLOUD_EVENTS_PROTOCOL_NAME.to_string()
    } else {
        cloud_event.r#type
    };
    let untyped_binary =
        content_type.is_none() && matches!(cloud_event.data, Some(PbData::BinaryData(_)));
    let content_type = content_type.as_deref().unwrap_or(DataContentType::JSON);

    let schema = schema_key(version.as_str());
    let dataschema = cloud_event
        .attributes
        .get(schema)
        .map(attr_as_str)
        .filter(|s| !s.is_empty());

    let mut builder = EventBuilderV10::new().id(ce_id).source(source).ty(ty);

    // Preserve the native data variant. ProtoData becomes the complete encoded
    // `google.protobuf.Any` (including `type_url`), rather than lossy-decoding
    // only its value bytes as UTF-8.
    let data = match cloud_event.data {
        Some(PbData::TextData(text)) if is_json_content_type(content_type) => {
            Some(match serde_json::from_str(&text) {
                Ok(json) => Data::Json(json),
                Err(_) if allow_reply_text || json_text_fallback => Data::String(text),
                Err(error) => return Err(error.into()),
            })
        }
        Some(PbData::TextData(text)) => Some(Data::String(text)),
        Some(PbData::BinaryData(bytes)) => Some(Data::Binary(bytes)),
        Some(PbData::ProtoData(any)) => Some(Data::Binary(any.encode_to_vec())),
        None => None,
    };
    if let Some(data) = data {
        builder = match &dataschema {
            Some(ds) => builder.data_with_schema(content_type, ds.as_str(), data),
            None => builder.data(content_type, data),
        };
    }

    if !topic.is_empty() {
        builder = builder.subject(topic);
    }

    // Extract the standard CE `time` attribute instead of skipping it.
    if let Some(v) = cloud_event.attributes.get(ProtocolKey::TIME) {
        match &v.attr {
            Some(PbAttr::CeTimestamp(ts)) => {
                if let Some(dt) = chrono::DateTime::from_timestamp(ts.seconds, ts.nanos as u32) {
                    builder = builder.time(dt);
                }
            }
            Some(PbAttr::CeString(s)) => {
                builder = builder.time(s.clone());
            }
            _ => {}
        }
    }

    for (k, v) in cloud_event.attributes {
        if crate::common::metadata::is_sensitive(&k)
            || k == schema
            || matches!(
                k.as_str(),
                ProtocolKey::SUBJECT | ProtocolKey::TIME | ProtocolKey::DATA_CONTENT_TYPE
            )
        {
            continue;
        }
        builder = match v.attr {
            Some(PbAttr::CeBoolean(value)) => builder.extension(k.as_str(), value),
            Some(PbAttr::CeInteger(value)) => builder.extension(k.as_str(), i64::from(value)),
            Some(PbAttr::CeString(value))
            | Some(PbAttr::CeUri(value))
            | Some(PbAttr::CeUriRef(value)) => builder.extension(k.as_str(), value),
            Some(PbAttr::CeBytes(value)) => {
                let value = String::from_utf8(value).map_err(|_| {
                    Error::InvalidMessage(format!(
                        "CloudEvent byte extension {k:?} cannot be represented by the native \
                         CloudEvents extension model"
                    ))
                })?;
                builder.extension(k.as_str(), value)
            }
            // The Rust extension model has no timestamp variant. Prost's
            // RFC 3339 formatter preserves the instant at nanosecond precision.
            Some(PbAttr::CeTimestamp(value)) => builder.extension(k.as_str(), value.to_string()),
            None => builder,
        };
    }
    // Both versions share the builder fields. The SDK remaps dataschema
    // to schemaurl when moving an event into a 0.3 builder.
    let mut event = builder
        .build()
        .and_then(|event| match version {
            SpecVersion::V03 => EventBuilderV03::from(event).build(),
            SpecVersion::V10 => Ok(event),
        })
        .map_err(|e| Error::Protocol {
            transport: "grpc",
            message: format!("cloudevents build error: {e}"),
        })?;
    if untyped_binary {
        use cloudevents::AttributesWriter;
        // The public data builder requires a type even for an opaque payload.
        event.set_datacontenttype(None::<String>);
    }
    Ok(event)
}

/// Build a heartbeat CloudEvent.
pub(crate) fn build_heartbeat(
    config: &GrpcConfig,
    consumer_group: &str,
    items: &[(String, String)],
) -> Result<PbCloudEvent> {
    let mut attrs = common_attributes(
        config,
        EventMeshProtocolType::EventMeshMessage,
        DEFAULT_SPEC_VERSION,
    );
    attrs.insert(ProtocolKey::CONSUMERGROUP.into(), attr_str(consumer_group));
    attrs.insert(ProtocolKey::CLIENT_TYPE.into(), attr_int(2)); // SUB
    attrs.insert(
        ProtocolKey::DATA_CONTENT_TYPE.into(),
        attr_str(DataContentType::JSON),
    );

    let heartbeat_items: Vec<crate::model::HeartbeatItem> = items
        .iter()
        .map(|(topic, url)| crate::model::HeartbeatItem {
            topic: topic.clone(),
            url: if url.is_empty() {
                SDK_STREAM_URL.to_string()
            } else {
                url.clone()
            },
        })
        .collect();
    let text = serde_json::to_string(&heartbeat_items)?;
    Ok(base_event(attrs, Some(PbData::TextData(text))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Credentials, Endpoint, GrpcConfig, Identity};

    const PRODUCER_GROUP: &str = "pg";
    const CONSUMER_GROUP: &str = "cg";

    fn cfg() -> GrpcConfig {
        GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205).unwrap())
            .with_identity(Identity::default().with_env("env").with_idc("idc"))
    }

    #[test]
    fn native_publish_reuses_payload_allocation() {
        for content_type in ["text/plain", "application/octet-stream"] {
            let message = EventMeshMessage::builder()
                .topic("orders")
                .content("x".repeat(4096))
                .data_content_type(content_type)
                .build()
                .unwrap();
            let payload = message.content().as_ptr();
            let wire = from_event_mesh_message(message, &cfg(), PRODUCER_GROUP).unwrap();
            match wire.data.unwrap() {
                PbData::TextData(text) => assert_eq!(payload, text.as_ptr()),
                PbData::BinaryData(bytes) => assert_eq!(payload, bytes.as_ptr()),
                _ => panic!("unexpected data variant"),
            }
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_publish_reuses_binary_payload_allocation() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let bytes = vec![0xff; 4096];
        let payload = bytes.as_ptr();
        let event = EventBuilderV10::new()
            .id("id")
            .ty("binary")
            .source("/orders")
            .subject("orders")
            .data("application/octet-stream", bytes)
            .build()
            .unwrap();
        let wire = from_cloudevent(event, &cfg(), PRODUCER_GROUP).unwrap();
        let Some(PbData::BinaryData(bytes)) = wire.data else {
            panic!("expected binary data");
        };
        assert_eq!(payload, bytes.as_ptr());
    }

    #[test]
    fn native_text_preserves_the_rust_1_9_grpc_wire_contract() {
        // Rust 1.9.0 at da665d1d3 used string attributes for both IDs, TTL
        // and subject. Its consumer required both IDs before dispatch.
        let fields = [
            ("protocoltype", "eventmeshmessage"),
            ("protocoldesc", "grpc-cloud-event"),
            ("subject", "orders"),
            ("seqnum", "order-42"),
            ("uniqueid", "dedup-42"),
            ("ttl", "7000"),
            ("datacontenttype", "text/plain"),
            ("region", "east"),
        ];
        let legacy = PbCloudEvent {
            id: "envelope-42".into(),
            source: "/".into(),
            spec_version: "1.0".into(),
            r#type: "org.apache.eventmesh".into(),
            attributes: fields
                .iter()
                .map(|&(k, v)| (k.to_owned(), attr_str(v)))
                .collect(),
            data: Some(PbData::TextData("订单 42".into())),
        };
        let message = decode_stream_frame(legacy.clone(), false)
            .unwrap()
            .unwrap()
            .into_event_mesh()
            .unwrap();
        assert_eq!(message.topic(), "orders");
        assert_eq!(message.content(), "订单 42");
        assert_eq!(message.biz_seq_no(), Some("order-42"));
        assert_eq!(message.unique_id(), Some("dedup-42"));
        assert_eq!(message.ttl_millis(), Some(7000));
        assert_eq!(message.get_prop("region"), Some("east"));
        let wire = from_event_mesh_message(message, &cfg(), PRODUCER_GROUP).unwrap();
        for (key, value) in fields {
            assert_eq!(
                wire.attributes[key].attr,
                Some(PbAttr::CeString(value.into()))
            );
        }
        assert_eq!(wire.data, legacy.data);
    }

    #[test]
    fn stream_control_frames_require_an_explicit_status() {
        let subscription = build_subscription_event(
            &cfg(),
            CONSUMER_GROUP,
            EventMeshProtocolType::EventMeshMessage,
            None,
            &[Subscription::new("orders")],
        )
        .unwrap();
        assert!(matches!(
            decode_stream_frame(subscription, false),
            Err(Error::Protocol {
                transport: "grpc",
                ..
            })
        ));
    }

    #[test]
    fn stream_rejections_are_not_deliveries_even_when_reply_ids_are_echoed() {
        let mut reply = from_event_mesh_message(
            EventMeshMessage::new("orders", "").unwrap(),
            &cfg(),
            PRODUCER_GROUP,
        )
        .unwrap();
        mark_as_reply(&mut reply);
        let subscription = build_subscription_event(
            &cfg(),
            CONSUMER_GROUP,
            EventMeshProtocolType::EventMeshMessage,
            None,
            &[Subscription::new("orders")],
        )
        .unwrap();
        for mut frame in [reply, subscription] {
            frame.attributes.insert("statuscode".into(), attr_str("7"));
            frame
                .attributes
                .insert("responsemessage".into(), attr_str("invalid body"));
            assert!(matches!(
                decode_stream_frame(frame.clone(), false),
                Err(Error::Server { code: 7, message }) if message == "invalid body"
            ));
            frame.attributes.insert("statuscode".into(), attr_int(0));
            assert!(decode_stream_frame(frame.clone(), false).unwrap().is_none());
            frame
                .attributes
                .insert("statuscode".into(), attr_str("bad"));
            assert!(matches!(
                decode_stream_frame(frame, false),
                Err(Error::Protocol { .. })
            ));
        }
    }

    #[test]
    fn unary_status_requires_a_marked_delivery_to_be_a_business_extension() {
        let mut event = from_event_mesh_message(
            EventMeshMessage::new("orders", "reply").unwrap(),
            &cfg(),
            PRODUCER_GROUP,
        )
        .unwrap();
        event.attributes.insert("statuscode".into(), attr_str("22"));
        // Runtime failures can echo the entire request, including its IDs.
        assert!(matches!(
            decode_request_reply(event.clone()),
            Err(Error::Server { code: 22, .. })
        ));
        mark_as_reply(&mut event);
        let reply = decode_request_reply(event.clone())
            .unwrap()
            .into_event_mesh()
            .unwrap();
        assert_eq!(
            reply.delivery_context().unwrap().attribute("statuscode"),
            Some("22")
        );
        event.attributes.remove("seqnum");
        event.attributes.remove("uniqueid");
        assert!(matches!(
            decode_request_reply(event),
            Err(Error::Server { code: 22, .. })
        ));
    }

    #[test]
    fn stream_delivery_accepts_either_id_and_a_status_extension() {
        let mut delivery = from_event_mesh_message(
            EventMeshMessage::new("orders", "created").unwrap(),
            &cfg(),
            PRODUCER_GROUP,
        )
        .unwrap();
        delivery.attributes.insert("statuscode".into(), attr_int(3));
        for key in ["uniqueid", "seqnum"] {
            let mut frame = delivery.clone();
            frame.attributes.remove(key);
            let message = decode_stream_frame(frame, false).unwrap().unwrap();
            assert_eq!(message.into_event_mesh().unwrap().content(), "created");
        }
    }

    #[test]
    fn native_payload_requires_valid_utf8_even_in_binary_and_any_fields() {
        let mut event = from_event_mesh_message(
            EventMeshMessage::new("orders", "created").unwrap(),
            &cfg(),
            PRODUCER_GROUP,
        )
        .unwrap();
        event.data = Some(PbData::BinaryData("订单".as_bytes().to_vec()));
        let message = decode_message(event.clone(), false)
            .unwrap()
            .into_event_mesh()
            .unwrap();
        assert_eq!(message.content(), "订单");
        for data in [
            PbData::BinaryData(vec![0xff]),
            PbData::ProtoData(PbAny {
                type_url: "urn:test".into(),
                value: vec![0xff],
            }),
        ] {
            event.data = Some(data);
            assert!(matches!(
                decode_message(event.clone(), false),
                Err(Error::InvalidMessage(_))
            ));
        }
    }

    #[test]
    fn binary_cloud_event_never_decodes_as_native_text() {
        let mut event = base_event(HashMap::new(), Some(PbData::BinaryData(vec![0, 128, 255])));
        for (key, value) in [
            ("protocoltype", "cloudevents"),
            ("subject", "orders"),
            ("datacontenttype", "application/octet-stream"),
        ] {
            event.attributes.insert(key.into(), attr_str(value));
        }
        #[cfg(feature = "cloud_events")]
        assert!(matches!(
            decode_message(event, false),
            Ok(Message::CloudEvent(event))
                if event.data() == Some(&cloudevents::Data::Binary(vec![0, 128, 255]))
        ));
        #[cfg(not(feature = "cloud_events"))]
        assert!(matches!(
            decode_message(event, false),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn new_config_fields_and_role_groups_reach_wire_attributes() {
        let config = cfg()
            .with_identity(
                Identity::default()
                    .with_env("prod")
                    .with_idc("east")
                    .with_system("checkout")
                    .with_process_id("42")
                    .with_ip("192.0.2.10"),
            )
            .with_credentials(
                Credentials::new()
                    .with_basic("alice", "secret")
                    .with_token("token"),
            );
        let publish = from_event_mesh_message(
            EventMeshMessage::new("orders", "created").unwrap(),
            &config,
            PRODUCER_GROUP,
        )
        .unwrap();
        let subscriptions = [Subscription::new("orders")];
        let subscribe = build_subscription_event(
            &config,
            CONSUMER_GROUP,
            EventMeshProtocolType::EventMeshMessage,
            None,
            &subscriptions,
        )
        .unwrap();

        for (key, expected) in [
            (ProtocolKey::ENV, "prod"),
            (ProtocolKey::IDC, "east"),
            (ProtocolKey::SYS, "checkout"),
            (ProtocolKey::PID, "42"),
            (ProtocolKey::IP, "192.0.2.10"),
            (ProtocolKey::USERNAME, "alice"),
            (ProtocolKey::PASSWD, "secret"),
        ] {
            assert_eq!(
                publish.attributes.get(key).map(attr_as_str).as_deref(),
                Some(expected)
            );
        }
        assert!(!publish.attributes.contains_key("token"));
        assert!(!subscribe.attributes.contains_key("token"));
        assert_eq!(
            publish
                .attributes
                .get(ProtocolKey::PRODUCERGROUP)
                .map(attr_as_str)
                .as_deref(),
            Some(PRODUCER_GROUP)
        );
        assert_eq!(
            subscribe
                .attributes
                .get(ProtocolKey::CONSUMERGROUP)
                .map(attr_as_str)
                .as_deref(),
            Some(CONSUMER_GROUP)
        );
    }

    #[test]
    fn timestamp_extensions_preserve_nanoseconds_across_the_epoch() {
        for (seconds, expected) in [
            (1, "1970-01-01T00:00:01.000000001Z"),
            (-1, "1969-12-31T23:59:59.000000001Z"),
        ] {
            let mut wire = from_event_mesh_message(
                EventMeshMessage::new("orders", "order").unwrap(),
                &cfg(),
                PRODUCER_GROUP,
            )
            .unwrap();
            wire.attributes.insert(
                "expires".into(),
                PbCloudEventAttributeValue {
                    attr: Some(PbAttr::CeTimestamp(prost_types::Timestamp {
                        seconds,
                        nanos: 1,
                    })),
                },
            );

            #[cfg(feature = "cloud_events")]
            {
                let event = to_cloudevent(wire.clone(), false).unwrap();
                assert_eq!(event.extension("expires").unwrap().to_string(), expected);
            }
            let message = to_event_mesh_message(wire).unwrap();
            assert_eq!(message.get_prop("expires"), Some(expected));
        }
    }

    #[test]
    fn round_trips_message_to_cloud_event() {
        let cfg = cfg();
        let msg = EventMeshMessage::builder()
            .topic("test-topic")
            .content("hello")
            .biz_seq_no("seq-1")
            .unique_id("uid-1")
            .prop("custom", "val")
            .build()
            .unwrap();
        let ce = from_event_mesh_message(msg, &cfg, PRODUCER_GROUP).unwrap();
        assert_eq!(get_subject(&ce), "test-topic");
        assert_eq!(get_seq_num(&ce), "seq-1");
        assert_eq!(ce.data, Some(PbData::TextData("hello".into())));
        assert_eq!(ce.attributes.get("custom").map(attr_as_str).unwrap(), "val");

        let back = to_event_mesh_message(ce).unwrap();
        assert_eq!(back.topic(), "test-topic");
        assert_eq!(back.content(), "hello");
    }

    #[test]
    fn decodes_java_compatible_whitespace_content_and_unbounded_ttl() {
        let cfg = cfg();
        let msg = EventMeshMessage::builder()
            .topic("test-topic")
            .content(" \t")
            .build()
            .unwrap();
        let mut wire = from_event_mesh_message(msg, &cfg, PRODUCER_GROUP).unwrap();
        // A Java peer can send TTL values that Rust must preserve on receive
        // even though they are rejected for a new outbound operation.
        wire.attributes
            .insert(ProtocolKey::TTL.into(), attr_str("2147483648"));
        let decoded = to_event_mesh_message(wire).unwrap();
        assert_eq!(decoded.content(), " \t");
        assert_eq!(decoded.get_prop(ProtocolKey::TTL), None);
        assert_eq!(decoded.ttl_millis(), Some(2_147_483_648));

        let msg = EventMeshMessage::builder()
            .topic("test-topic")
            .content("payload")
            .ttl_millis(4000)
            .build()
            .unwrap();
        let mut wire = from_event_mesh_message(msg, &cfg, PRODUCER_GROUP).unwrap();
        wire.attributes
            .insert(ProtocolKey::TTL.into(), attr_str("java-specific"));
        assert!(to_event_mesh_message(wire).is_err());
    }

    #[test]
    fn builds_subscription_event_with_url() {
        let cfg = cfg();
        let items = vec![Subscription::new("t")];
        let ce = build_subscription_event(
            &cfg,
            CONSUMER_GROUP,
            EventMeshProtocolType::EventMeshMessage,
            Some("http://x/y"),
            &items,
        )
        .unwrap();
        assert_eq!(
            ce.attributes.get("url").map(attr_as_str).unwrap(),
            "http://x/y"
        );
        assert_eq!(
            ce.attributes.get("consumergroup").map(attr_as_str).unwrap(),
            "cg"
        );
        // The topic list is carried as JSON in text_data.
        assert!(get_text_data(ce.data).unwrap().contains("\"topic\":\"t\""));
    }

    #[test]
    fn parses_response_code() {
        let mut ce = PbCloudEvent::default();
        ce.attributes
            .insert(ProtocolKey::GRPC_RESPONSE_CODE.into(), attr_str("0"));
        ce.attributes
            .insert(ProtocolKey::GRPC_RESPONSE_MESSAGE.into(), attr_str("ok"));
        let resp = to_response(&ce);
        assert!(resp.is_success());
        assert_eq!(resp.message.as_deref(), Some("ok"));
    }

    #[test]
    fn response_time_decodes_java_timestamps_as_epoch_millis() {
        let mut wire = PbCloudEvent::default();
        for (seconds, nanos, expected) in [
            (1_735_689_600, 987_654_321, Some(1_735_689_600_987)),
            (-1, 999_999_999, Some(-1)),
            (0, -1, None),
            (0, 1_000_000_000, None),
            (i64::MAX, 0, None),
            (i64::MAX / 1_000, 999_000_000, None),
        ] {
            wire.attributes.insert(
                ProtocolKey::GRPC_RESPONSE_TIME.into(),
                PbCloudEventAttributeValue {
                    attr: Some(PbAttr::CeTimestamp(prost_types::Timestamp {
                        seconds,
                        nanos,
                    })),
                },
            );
            assert_eq!(to_response(&wire).time, expected);
        }
        wire.attributes.insert("time".into(), attr_str("1234"));
        assert_eq!(to_response(&wire).time, Some(1234));
    }

    #[test]
    fn encoders_reject_invalid_java_extension_names_without_renaming() {
        let message = EventMeshMessage::new("orders", "payload")
            .unwrap()
            .with_property("order-id", "42")
            .unwrap();
        assert!(matches!(
            from_event_mesh_message(message, &cfg(), PRODUCER_GROUP),
            Err(Error::InvalidMessage(reason)) if reason.contains("order-id")
        ));
        #[cfg(feature = "cloud_events")]
        {
            use cloudevents::{EventBuilder, EventBuilderV10};
            let event = EventBuilderV10::new()
                .id("id")
                .source("/")
                .ty("orders")
                .subject("orders")
                .data("text/plain", "payload")
                .extension("orderId", "42")
                .build()
                .unwrap();
            assert!(matches!(
                from_cloudevent(event, &cfg(), PRODUCER_GROUP),
                Err(Error::InvalidMessage(reason)) if reason.contains("orderId")
            ));
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn malformed_json_remains_an_error_outside_java_reply_compatibility() {
        let mut wire = base_event(HashMap::new(), Some(PbData::TextData("pong".into())));
        wire.attributes.insert("uniqueid".into(), attr_str("id"));
        wire.attributes
            .insert("datacontenttype".into(), attr_str("application/json"));
        assert!(matches!(
            to_cloudevent(wire.clone(), false),
            Err(Error::Codec(_))
        ));
        mark_as_reply(&mut wire);
        wire.attributes
            .insert("datacontenttype".into(), attr_str("application/order+json"));
        assert!(matches!(
            to_cloudevent(wire.clone(), false),
            Err(Error::Codec(_))
        ));
        wire.attributes.remove("datacontenttype");
        assert!(matches!(to_cloudevent(wire, false), Err(Error::Codec(_))));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloudevent_v03_roundtrip_uses_schemaurl_and_preserves_version() {
        use cloudevents::{event::SpecVersion, AttributesReader, EventBuilder, EventBuilderV03};

        let original = EventBuilderV03::new()
            .id("ce-03")
            .source("urn:orders")
            .ty("order.created")
            .subject("orders")
            .data_with_schema("text/plain", "https://example.com/schema", "order")
            .extension("priority", 1_i64)
            .build()
            .unwrap();
        let wire = from_cloudevent(original.clone(), &cfg(), PRODUCER_GROUP).unwrap();
        assert_eq!(wire.spec_version, "0.3");
        assert_eq!(
            attr_as_str(&wire.attributes[ProtocolKey::PROTOCOL_VERSION]),
            "0.3"
        );
        assert_eq!(
            attr_as_str(&wire.attributes["schemaurl"]),
            "https://example.com/schema"
        );
        assert!(!wire.attributes.contains_key(ProtocolKey::DATA_SCHEMA));
        let received = to_cloudevent(wire, false).unwrap();
        assert_eq!(received.specversion(), SpecVersion::V03);
        assert_eq!(received.dataschema(), original.dataschema());
        assert_eq!(received.extension("schemaurl"), None);
        assert_eq!(
            received.extension("priority"),
            original.extension("priority")
        );
        assert_eq!(received.data(), original.data());
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn unknown_cloud_event_versions_are_not_silently_upgraded() {
        let mut wire = base_event(HashMap::new(), None);
        wire.spec_version = "2.0".into();
        assert!(matches!(
            to_cloudevent(wire, false),
            Err(Error::Unsupported(message)) if message.contains("2.0")
        ));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloudevent_roundtrip_preserves_fields() {
        use cloudevents::{event::ExtensionValue, AttributesReader, EventBuilder, EventBuilderV10};

        let original = EventBuilderV10::new()
            .id("my-ce-id")
            .source("http://example.com/src")
            .ty("com.example.event")
            .time("2023-07-13T12:00:00Z")
            .data_with_schema(
                "application/json",
                "http://example.com/schema",
                r#"{"k":"v"}"#.to_string(),
            )
            .extension("boolext", true)
            .extension("intext", 42i64)
            .extension("strext", "hello")
            .build()
            .unwrap();

        let cfg = cfg();
        let pb = from_cloudevent(original, &cfg, PRODUCER_GROUP).unwrap();

        // id is preserved, not replaced with a random UUID.
        assert_eq!(pb.id, "my-ce-id");

        // time is preserved as CeTimestamp.
        match pb
            .attributes
            .get(ProtocolKey::TIME)
            .and_then(|v| v.attr.as_ref())
        {
            Some(PbAttr::CeTimestamp(_)) => {}
            other => panic!("expected CeTimestamp for time, got {other:?}"),
        }

        // dataschema is preserved as CeUri.
        match pb
            .attributes
            .get(ProtocolKey::DATA_SCHEMA)
            .and_then(|v| v.attr.as_ref())
        {
            Some(PbAttr::CeUri(s)) => assert_eq!(s, "http://example.com/schema"),
            other => panic!("expected CeUri for dataschema, got {other:?}"),
        }

        // Typed extensions preserve their wire types.
        match pb.attributes.get("boolext").and_then(|v| v.attr.as_ref()) {
            Some(PbAttr::CeBoolean(true)) => {}
            other => panic!("expected CeBoolean(true) for boolext, got {other:?}"),
        }
        match pb.attributes.get("intext").and_then(|v| v.attr.as_ref()) {
            Some(PbAttr::CeInteger(42)) => {}
            other => panic!("expected CeInteger(42) for intext, got {other:?}"),
        }

        // Round-trip back to a native CE.
        let back = to_cloudevent(pb, false).unwrap();
        assert_eq!(back.id(), "my-ce-id");
        assert_eq!(back.ty(), "com.example.event");
        assert!(back.time().is_some());
        assert!(back.dataschema().is_some());
        assert!(matches!(
            back.extension("boolext"),
            Some(ExtensionValue::Boolean(true))
        ));
        assert!(matches!(
            back.extension("intext"),
            Some(ExtensionValue::Integer(42))
        ));
        assert!(matches!(
            back.data(),
            Some(cloudevents::Data::Json(value)) if value == &serde_json::json!({"k": "v"})
        ));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_payload_uses_the_runtime_content_type_field() {
        use cloudevents::{Data, EventBuilder, EventBuilderV10};

        let json = br#"{"value":1}"#;
        for (content_type, data, expected) in [
            (
                "application/json",
                Data::Binary(json.to_vec()),
                PbData::TextData(String::from_utf8(json.to_vec()).unwrap()),
            ),
            (
                "text/plain",
                Data::Binary(b"hello".to_vec()),
                PbData::TextData("hello".into()),
            ),
            (
                "application/octet-stream",
                Data::String("hello".into()),
                PbData::BinaryData(b"hello".to_vec()),
            ),
            (
                // Java ProtoSupport treats this parameterized type as binary.
                "application/json; charset=utf-8",
                Data::Json(serde_json::json!({"value": 1})),
                PbData::BinaryData(json.to_vec()),
            ),
        ] {
            let event = EventBuilderV10::new()
                .id("payload")
                .source("urn:test")
                .ty("test")
                .subject("orders")
                .data(content_type, data)
                .build()
                .unwrap();
            let wire = from_cloudevent(event, &cfg(), PRODUCER_GROUP).unwrap();
            assert_eq!(wire.data, Some(expected), "{content_type}");
            assert_eq!(
                attr_as_str(&wire.attributes[ProtocolKey::DATA_CONTENT_TYPE]),
                content_type
            );
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_protobuf_payload_preserves_any_envelope_when_forwarded() {
        use cloudevents::{Data, EventBuilder, EventBuilderV10};

        let any = PbAny {
            type_url: "type.googleapis.com/example.Payload".into(),
            value: vec![0xff, 0x00, 0x80, 0x01],
        };
        let event = EventBuilderV10::new()
            .id("protobuf")
            .source("urn:test")
            .ty("test")
            .subject("orders")
            .data(DataContentType::PROTOBUF, Data::Binary(any.encode_to_vec()))
            .build()
            .unwrap();
        let wire = from_cloudevent(event, &cfg(), PRODUCER_GROUP).unwrap();
        assert_eq!(wire.data, Some(PbData::ProtoData(any.clone())));
        let received = to_cloudevent(wire, false).unwrap();
        let forwarded = from_cloudevent(received, &cfg(), PRODUCER_GROUP).unwrap();
        assert_eq!(forwarded.data, Some(PbData::ProtoData(any)));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_payload_rejects_invalid_text_or_protobuf_locally() {
        use cloudevents::{Data, EventBuilder, EventBuilderV10};

        for (content_type, expected_error) in [
            ("text/plain", "UTF-8"),
            ("application/json; charset=utf-8", "valid JSON"),
            (DataContentType::PROTOBUF, "google.protobuf.Any"),
        ] {
            let event = EventBuilderV10::new()
                .id("invalid-payload")
                .source("urn:test")
                .ty("test")
                .subject("orders")
                .data(content_type, Data::Binary(vec![0xff]))
                .build()
                .unwrap();
            let error = from_cloudevent(event, &cfg(), PRODUCER_GROUP).unwrap_err();
            assert!(
                matches!(error, Error::InvalidMessage(message) if message.contains(expected_error))
            );
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn received_cloud_event_has_one_subject_when_rerouted_as_json() {
        use cloudevents::{AttributesReader, AttributesWriter, EventBuilder, EventBuilderV10};

        let original = EventBuilderV10::new()
            .id("forwarded-event")
            .source("urn:test")
            .ty("test")
            .subject("original-topic")
            .data("application/json", serde_json::json!({"value": 1}))
            .build()
            .unwrap();
        let wire = from_cloudevent(original.clone(), &cfg(), PRODUCER_GROUP).unwrap();
        let mut received = to_cloudevent(wire, false).unwrap();
        assert_eq!(received.extension("subject"), None);
        received.set_subject(Some("forwarded-topic"));

        // HTTP and TCP use CloudEvents JSON. A stale subject extension used to
        // serialize after the standard attribute and overwrite the new route.
        let json = serde_json::to_string(&received).unwrap();
        assert_eq!(json.matches("\"subject\":").count(), 1);
        let forwarded: cloudevents::Event = serde_json::from_str(&json).unwrap();
        assert_eq!(forwarded.subject(), Some("forwarded-topic"));
        assert_eq!(forwarded.id(), original.id());
        assert_eq!(forwarded.data(), original.data());
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn rejects_cloudevent_integer_extensions_outside_int32_range() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("id")
            .source("/")
            .ty("test")
            .extension("toolarge", i64::from(i32::MAX) + 1)
            .build()
            .unwrap();

        assert!(matches!(
            from_cloudevent(event, &cfg(), PRODUCER_GROUP),
            Err(Error::InvalidMessage(message))
                if message.contains("toolarge") && message.contains("int32")
        ));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn to_cloudevent_leaves_missing_data_absent() {
        let pb = PbCloudEvent {
            id: "empty-id".into(),
            source: "/".into(),
            spec_version: "1.0".into(),
            r#type: "com.example.empty".into(),
            ..Default::default()
        };

        assert!(to_cloudevent(pb, false).unwrap().data().is_none());
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn to_cloudevent_preserves_complete_protobuf_any_as_binary() {
        let any = PbAny {
            type_url: "type.googleapis.com/example.Payload".into(),
            value: vec![0xff, 0x00, 0x80, 0x01],
        };
        let expected = any.encode_to_vec();
        let mut pb = PbCloudEvent {
            id: "proto-id".into(),
            source: "/".into(),
            spec_version: "1.0".into(),
            r#type: "com.example.proto".into(),
            data: Some(PbData::ProtoData(any)),
            ..Default::default()
        };
        pb.attributes.insert(
            ProtocolKey::DATA_CONTENT_TYPE.into(),
            attr_str(DataContentType::PROTOBUF),
        );

        match to_cloudevent(pb, false).unwrap().data() {
            Some(cloudevents::Data::Binary(bytes)) => assert_eq!(bytes, &expected),
            other => panic!("expected encoded protobuf Any bytes, got {other:?}"),
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn to_cloudevent_preserves_binary_data() {
        use cloudevents::AttributesReader;
        let mut pb = PbCloudEvent {
            id: "bin-id".into(),
            source: "/".into(),
            spec_version: "1.0".into(),
            r#type: "com.example.binary".into(),
            ..Default::default()
        };
        pb.attributes.insert(
            ProtocolKey::DATA_CONTENT_TYPE.into(),
            attr_str("application/octet-stream"),
        );
        pb.data = Some(PbData::BinaryData(vec![0, 1, 2, 3]));

        let ce = to_cloudevent(pb, false).unwrap();
        assert_eq!(ce.ty(), "com.example.binary");
        match ce.data() {
            Some(cloudevents::Data::Binary(b)) => assert_eq!(b, &[0, 1, 2, 3]),
            other => panic!("expected binary data, got {other:?}"),
        }
    }
}
