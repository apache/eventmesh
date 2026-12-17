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
use crate::common::{ProtocolKey, SDK_LANGUAGE};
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
    m.insert(ProtocolKey::LANGUAGE.into(), attr_str(SDK_LANGUAGE));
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
pub(super) fn build_subscription_event(
    config: &GrpcConfig,
    consumer_group: &str,
    url: Option<&str>,
    items: &[Subscription],
) -> Result<PbCloudEvent> {
    let mut attrs = common_attributes(
        config,
        EventMeshProtocolType::EventMeshMessage,
        DEFAULT_SPEC_VERSION,
    );
    attrs.insert(ProtocolKey::CONSUMERGROUP.into(), attr_str(consumer_group));
    attrs.insert(
        ProtocolKey::DATA_CONTENT_TYPE.into(),
        attr_str(DataContentType::JSON),
    );
    if let Some(url) = url {
        attrs.insert(ProtocolKey::URL.into(), attr_str(url));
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
    let seq_num = id_or_generate(message.biz_seq_no);
    let unique_id = id_or_generate(message.unique_id);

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
pub(super) fn check_stream_control(event: &PbCloudEvent) -> Result<bool> {
    let has_status = event
        .attributes
        .contains_key(ProtocolKey::GRPC_RESPONSE_CODE);
    let reply_response = has_status && is_subscription_reply(event);
    if has_delivery_id(event) && !reply_response {
        return Ok(false);
    }
    to_response(event).ensure_success(if reply_response {
        "stream reply rejected"
    } else {
        "stream subscription rejected"
    })?;
    Ok(true)
}

pub(super) fn decode_stream_frame(
    event: PbCloudEvent,
    json_text_fallback: bool,
) -> Result<Option<Message>> {
    if check_stream_control(&event)? {
        return Ok(None);
    }
    decode_message(event, json_text_fallback).map(Some)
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
        id: uuid::Uuid::new_v4().to_string(),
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

#[cfg(feature = "cloud_events")]
fn schema_key(version: &str) -> &'static str {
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
    let seq_num = id_or_generate(
        crate::transport::metadata::cloud_event_sequence(&event, SEQNUM_FIRST)
            .map(ToString::to_string),
    );
    // UNIQUE_ID: preserve an existing extension, otherwise generate one.
    // Do NOT clobber it with the CE id — the CE id travels in the top-level
    // `id` field (see below) and cross-language consumers dedup on that.
    let unique_id = id_or_generate(
        event
            .extension(ProtocolKey::UNIQUE_ID)
            .map(ToString::to_string),
    );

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
            || classify(k) != WireAttribute::Message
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
        EventMeshProtocolType::CloudEvents.as_str().to_owned()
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

/// Skip the RPC when all tracked subscriptions are awaiting cleanup.
pub(super) fn build_heartbeat<'a>(
    config: &GrpcConfig,
    consumer_group: &str,
    items: impl Iterator<Item = (&'a str, Option<&'a str>)>,
) -> Result<Option<PbCloudEvent>> {
    let items: Vec<_> = items
        .map(|(topic, url)| crate::model::HeartbeatItem {
            topic,
            url: url.unwrap_or(SDK_STREAM_URL),
        })
        .collect();
    if items.is_empty() {
        return Ok(None);
    }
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

    let text = serde_json::to_string(&items)?;
    Ok(Some(base_event(attrs, Some(PbData::TextData(text)))))
}

#[cfg(test)]
mod tests;
