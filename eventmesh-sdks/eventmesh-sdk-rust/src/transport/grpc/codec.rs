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

//! 用户态消息类型与 CloudEvents Protobuf 传输格式之间的相互转换。
//!
//! 这里的辅助方法全部采用自由函数风格（与 [`crate::transport::http::codec`] 保持一致）：
//! 编码方向是用户消息 → `PbCloudEvent`，解码方向是 `PbCloudEvent` → 用户消息。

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

/// EventMesh 内部事件使用的 CloudEvent `type`。
const CLOUD_EVENT_TYPE: &str = "org.apache.eventmesh";
/// 默认的 CloudEvent `source`（URI reference `/`）。
const DEFAULT_SOURCE: &str = "/";
const DEFAULT_SPEC_VERSION: &str = "1.0";

/// 判断该 content-type 在协议层是否应按文本数据传输。
pub(crate) fn is_text_content(content_type: &str) -> bool {
    content_type.starts_with("text/")
        || content_type == DataContentType::JSON
        || content_type == DataContentType::XML
        || content_type.ends_with("+json")
        || content_type.ends_with("+xml")
}

/// 判断该 content-type 在协议层是否应按 Protobuf 数据传输。
pub(crate) fn is_proto_content(content_type: &str) -> bool {
    content_type == DataContentType::PROTOBUF
}

/// 构建每次请求都必须携带的通用客户端身份属性（`env/idc/ip/pid/sys/language/...`）。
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

/// 构建订阅用的 CloudEvent（`text_data` 中携带 `Subscription` 的 JSON 列表，
/// Webhook 模式下额外附带 `url`）。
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

/// 将 [`EventMeshMessage`] 编码为底层传输用的 CloudEvent，供原生发布与回复共用。
/// 仅针对 Producer 的校验应放在发布操作入口，而不是这里。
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

    // 确定 payload 的内容类型，未指定时默认使用 text/plain。
    let data_content_type = message
        .data_content_type
        .unwrap_or_else(|| DataContentType::TEXT_PLAIN.to_owned());

    // 传输层元数据一律按当前客户端重新生成；转发收到的消息时，
    // 绝不能沿用原发送方的鉴权凭据。
    for (k, v) in message.props {
        if !crate::common::metadata::is_reserved_property(&k) {
            crate::transport::validate_extension_name(&k)?;
            attrs.entry(k).or_insert_with(|| attr_str(v));
        }
    }

    let data = match message.content {
        content if is_text_content(&data_content_type) => Some(PbData::TextData(content)),
        content if is_proto_content(&data_content_type) => {
            // Java Producer 同样按完整的序列化 `Any` 解析；
            // 注意 Java SDK 1.12 的原生 Consumer 只读取 `text_data`。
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

/// 流式推送和一元 RPC 回复各自都会携带自己的协议类型标记。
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

/// 在一元 RPC 中，带有回复标记的帧来自业务响应方；Runtime 报错要么是独立响应帧，
/// 要么是回显我们发出的原始未标记请求。同一个标记在响应方的订阅流上含义不同。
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

/// 订阅确认响应没有投递 ID；被拒绝的回复则会同时回显原投递 ID 和回复标记，
/// 并附上 Runtime 状态码。而普通业务推送本身也可能自带名为 `statuscode` 的扩展字段。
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

/// 将收到的 CloudEvent 解码回 [`EventMeshMessage`]。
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

/// 提取服务端返回的 [`PublishResponse`]（包含 status_code、message、time）。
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
    // 只读取 `subject` 属性，切勿回退到 `source`。
    // 内部构造的事件会把 `source` 设为默认值 "/"，回退的话会把空 Topic 误判成 "/"。
    // 这与 Java SDK 中 `EventMeshCloudEventUtils.getSubject` 的行为一致。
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

/// 组装一个带全新 UUID 和通用信封字段的基础 CloudEvent。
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

/// 将 CloudEvent 标记为订阅流回复（通过双向流发回 Runtime）。
///
/// 这里会写入 `SUB_MESSAGE_TYPE = SUBSCRIPTION_REPLY`，同时保留回复原本声明的
/// content type 以及对应的数据变体。与 Java SDK 不同，这里不会把普通文本或二进制
/// payload 强行改标成 JSON。
///
/// 回复的 data 字段必须保持完整：EventMesh 的 `ReplyMessageProcessor` 会执行
/// `ServiceUtils.validateCloudEventData`，对文本类型要求 `textData` 非空。
/// 如果在这里清空数据，回复会在校验阶段失败，根本到不了 `producer.reply()`，
/// 从而导致 Request/Reply 彻底失效。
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

/// （可选）CloudEvents 互通：将原生 [`cloudevents::Event`] 转换为传输层 CloudEvent。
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
    // UNIQUE_ID：如果扩展里已有就原样保留，否则新生成一个。
    // 不要用 CloudEvent 自身的 `id` 覆盖它——CloudEvent `id` 走的是顶层 `id` 字段（见下文），
    // 跨语言消费端依赖顶层 `id` 来做去重。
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
    // Java 的 `ProtoSupport` 在未声明 media type 时会走 `binary_data`。
    let (declared_type, schema, data) = event.take_data();
    let content_type = declared_type.as_deref().or(match &data {
        Some(cloudevents::Data::Binary(_)) => None,
        Some(cloudevents::Data::Json(_)) => Some(DataContentType::JSON),
        _ => Some(DataContentType::TEXT_PLAIN),
    });
    if let Some(dct) = content_type {
        attrs.insert(ProtocolKey::DATA_CONTENT_TYPE.into(), attr_str(dct));
    }
    // 保留标准的 CloudEvent 属性（旧实现曾把这些字段丢掉了）。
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
    // 尽量保留带类型的扩展值（Boolean / Integer），不要一股脑全转成字符串。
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

    // Runtime 会根据声明的 content type 来决定校验哪个 Protobuf oneof 字段，
    // 这与 Rust 侧 CloudEvents 的 Data 枚举变体无关。
    // 特别地，UTF-8 字节里可能装的是文本或 JSON，而 `application/protobuf`
    // 携带的是完整序列化后的 `Any`，而不只是它的 `value` 字节。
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
    // Java 会把带参数的 JSON content-type 路由到 `binary_data`。
    // 这里独立于底层 Protobuf 字段（以及入站兼容 Java 错标回复的兜底逻辑），
    // 严格校验声明为 JSON 的文档是否合法。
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

/// （可选）CloudEvents 互通：将传输层 CloudEvent 解码回原生 [`cloudevents::Event`]。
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
    // Java 的 `SubStreamHandler` 连纯文本回复也会改标成 JSON。
    // 如果这类回复按 JSON 解析失败，就保留它声明的类型和原始文本。
    let allow_reply_text = content_type.as_deref() == Some(DataContentType::JSON)
        && is_subscription_reply(&cloud_event)
        && has_delivery_id(&cloud_event);
    // 优先使用 Protobuf 顶层 `id` 字段（标准 CloudEvent ID），而不是 EventMesh 专用的
    // `UNIQUE_ID` 扩展，确保跨语言消费端能正确去重和关联。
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

    // 尽量还原原始数据变体：`ProtoData` 编码回完整的 `google.protobuf.Any`
    // （包含 `type_url`），而不是把它的 `value` 字节有损地按 UTF-8 解出来。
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

    // 提取标准 CloudEvent `time` 属性，不要忽略它。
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
            // Rust 的 CloudEvents 扩展模型没有时间戳变体；prost 的 RFC 3339 格式化
            // 可以在纳秒精度下无损保留时间点。
            Some(PbAttr::CeTimestamp(value)) => builder.extension(k.as_str(), value.to_string()),
            None => builder,
        };
    }
    // 两个版本共用同一套 builder 字段；切回 0.3 builder 时 SDK 会自动把
    // `dataschema` 映射为 `schemaurl`。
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
        // 公开的 data builder 哪怕面对不透明二进制也要求传 content type，这里再手动清空。
        event.set_datacontenttype(None::<String>);
    }
    Ok(event)
}

/// 如果所有已跟踪的订阅都在等待清理，直接跳过本次心跳 RPC。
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
    attrs.insert(ProtocolKey::CLIENT_TYPE.into(), attr_int(2)); // SUB（订阅端）
    attrs.insert(
        ProtocolKey::DATA_CONTENT_TYPE.into(),
        attr_str(DataContentType::JSON),
    );

    let text = serde_json::to_string(&items)?;
    Ok(Some(base_event(attrs, Some(PbData::TextData(text)))))
}

#[cfg(test)]
mod tests;
