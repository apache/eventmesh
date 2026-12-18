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

//! EventMesh HTTP 线格式（Wire format）编解码器。
//!
//! 所有 HTTP 请求体均使用 `application/x-www-form-urlencoded` 格式。原生消息负载原样
//! 放入 `content` 字段；HTTP 来源的 CloudEvents 则以结构化 JSON 形式承载。由于 gRPC
//! Webhook 仅携带 CloudEvent 的 data 部分而丢失事件属性，因此接收通过 gRPC 发布的
//! CloudEvents 应改用 gRPC 流式订阅。
//! 整体线格式与 Java SDK 中的 `EventMeshMessageProducer`、`CloudEventProducer` 和
//! `EventMeshHttpConsumer` 保持一致。
//!
//! # 自建 Webhook 回调端点
//!
//! 除了使用内置的 [`WebhookServer`](crate::transport::http::WebhookServer) 之外，你也可以
//! 自行使用任意 HTTP 框架（axum、actix、原生 hyper 等）托管回调接口，并借助以下与框架
//! 无关的辅助函数解析 Runtime 推送：
//!
//! - [`parse_push_body`] — 将 form-urlencoded 格式的推送请求体解析为
//!   [`PushMessageRequestBody`]。
//! - [`PushMessageRequestBody::to_message`] — 结合请求头将其解码为 [`Message`]，
//!   自动保留其 EventMesh 原生消息或 CloudEvents 协议格式。
//! - [`WebhookReply`] — 使用 [`WebhookReply::ok()`]（状态码 1）确认消费成功，或使用
//!   [`WebhookReply::retry`]（状态码 2）要求 Runtime 重试投递。
//!
//! 完整的可运行示例请参见 `http_consumer_custom`。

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

/// Runtime 独立于消息协议版本解析 HTTP 命令版本。
const HTTP_COMMAND_VERSION: &str = "1.0";

/// 原生 EventMesh 消息以及 Webhook 控制类请求均使用 1.0 协议版本。
pub(super) const NATIVE_PROTOCOL_VERSION: &str = "1.0";

/// Runtime 服务端路径定义（对应 Java 侧的 `RequestURI.java`）。
///
/// EventMesh HTTP 服务端支持两套路由机制，并严格按以下顺序匹配：
///
/// 1. **基于路径（Path-based）**（`HandlerService`）：只要请求 URI 的前缀命中已注册路径，
///    就会直接派发给对应处理器，完全不看 `code` 请求头。`/eventmesh/subscribe/local` 和
///    `/eventmesh/unsubscribe/local` 就是按这种方式注册的
///    （`LocalSubscribeEventProcessor` / `LocalUnSubscribeEventProcessor`）。
///    这些路径处理器会把请求体按 JSON 解析：如果以 form-urlencoded 提交，`topic` 字段会被
///    当成普通字符串而无法反序列化为 `List<Subscription>`，因此**表单格式的订阅/退订请求
///    必须避开这些路径**。
/// 2. **基于 `code` 请求头（Code-header-based）**（`httpRequestProcessorTable`）：当没有
///    任何路径命中时，Runtime 会读取 `code` 请求头并按请求码查找处理器（如 SUBSCRIBE、
///    UNSUBSCRIBE、MSG_SEND_ASYNC、HEARTBEAT 等）。
///
/// 由于本 SDK 采用 `application/x-www-form-urlencoded` 请求体（与 Java SDK 一致），
/// **所有**操作——包括发布、订阅、退订和心跳——都必须发送到 [`uri::ROOT`] 这类不会触发
/// 路径处理器的 URI，从而回落到 `code` 请求头路由。把表单请求发到路径处理器会导致 Runtime
/// 端解码失败。
pub mod uri {
    /// 根路径——不匹配任何路径处理器，强制走 `code` 请求头路由。
    pub const ROOT: &str = "/";
    /// 心跳路径——服务端没有专用路径处理器，任意不命中的路径均可生效。
    pub const HEARTBEAT: &str = "/eventmesh/heartbeat";
}

/// EventMesh Runtime 在发布、订阅或心跳请求后返回的 JSON 响应体。
///
/// 对应 Java 侧的 `org.apache.eventmesh.common.protocol.http.body.Body`。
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

/// Webhook 消费者用来确认推送消息的 JSON 响应体。
/// Runtime 会从中读取 `retCode`（`ProtocolKey.RETCODE`）来判断投递是否成功，
/// 因此字段名**必须**保持小驼峰（camelCase）格式。
#[derive(Debug, Clone, Serialize)]
pub struct WebhookReply {
    /// EventMesh 客户端应答码。
    #[serde(rename = "retCode")]
    pub ret_code: i32,
    /// 可选的应答说明信息。
    #[serde(skip_serializing_if = "Option::is_none", rename = "retMsg")]
    pub ret_msg: Option<String>,
}

impl WebhookReply {
    /// 构造表示消费成功的应答。
    pub fn ok() -> Self {
        Self {
            ret_code: crate::common::status_code::ClientRetCode::Ok as i32,
            ret_msg: Some("OK".into()),
        }
    }

    /// 携带说明信息，请求 EventMesh 重新投递该消息。
    pub fn retry(msg: impl Into<String>) -> Self {
        Self {
            ret_code: crate::common::status_code::ClientRetCode::Retry as i32,
            ret_msg: Some(msg.into()),
        }
    }
}

/// Runtime 推送到消费者 Webhook URL 的 form-urlencoded 请求体。
///
/// 对应 Java 侧的 `PushMessageRequestBody`。表单中通过 `content` 携带消息体，
/// 并可选地通过 `extFields` 携带 JSON 编码的扩展元数据。
/// `Debug` 输出会主动隐藏原始消息内容和投递元数据，避免敏感信息泄露。
#[derive(Clone, Deserialize)]
pub struct PushMessageRequestBody {
    /// 业务负载；对于 HTTP 来源的 CloudEvents 推送，此处为结构化 CloudEvent JSON。
    pub content: String,
    /// 可选的业务流水号。
    #[serde(default)]
    pub bizseqno: Option<String>,
    /// 可选的应用级唯一 ID。
    #[serde(default, rename = "uniqueId")]
    pub unique_id: Option<String>,
    /// 可选的由 Runtime 生成的随机数。
    #[serde(default, rename = "randomNo")]
    pub random_no: Option<String>,
    /// 可选的目标 Topic。
    #[serde(default)]
    pub topic: Option<String>,
    /// JSON 字符串编码的 `Map<String,String>` 扩展属性。
    /// 其中可能混有凭据字段，建议通过 [`Self::to_message`] 获取过滤后的安全元数据。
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
    /// 将 Webhook 推送体解码为对外公开的 [`Message`] 信封。
    ///
    /// 优先读取 HTTP 请求头中的 `protocoltype`，缺失时回退到 `extFields`；如果两处均未
    /// 声明协议类型，则按原生 EventMesh 消息处理。内置 Webhook 服务端使用的也是同一套解码逻辑。
    ///
    /// 无论哪种消息格式，解码时都会剔除 `passwd` 和 `token` 等敏感凭据字段。对于原生消息，
    /// Runtime 实例请求头（`eventmeshcluster`、`eventmeship`、`eventmeshenv`、`eventmeshidc`）
    /// 会保留在[投递上下文](EventMeshMessage::delivery_context)中，而 `extFields` 里的同名
    /// 字段则保留为业务属性。
    ///
    /// 注意：针对原生 gRPC Protobuf 回调，Runtime 1.12.0 在表单编码前会把序列化后的 `Any`
    /// 强转成文本，因此即便表单解码成功，也无法保证原始字节未发生损坏。
    ///
    /// 解码结构化 HTTP CloudEvents 需要开启 `cloud_events` feature。对于非 JSON 媒体类型
    /// （例如 `application/json-seq`），普通 `data` 字符串会保持文本形态，显式 Base64
    /// 编码的数据会保持二进制形态；未指定媒体类型的 Base64 数据同样保持二进制形态。
    /// 即使开启了 `cloud_events` feature，发往 gRPC Webhook 的 CloudEvents 仍会返回
    /// [`crate::Error::Unsupported`]，因为 Runtime 在这种路径下只发送 data，丢失了原始的
    /// 事件 ID、source、type 和 specversion。
    /// 无效的 `protocoltype` 请求头、格式错误的 `extFields`、多处协议声明冲突以及未知协议
    /// 都会返回 [`crate::Error::Protocol`]；无效的 CloudEvents JSON 则返回 [`crate::Error::Codec`]。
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
        // Runtime 会把当前投递目标组写在外层表单里；内嵌的 CloudEvent 可能仍残留
        // 上一次投递时的路由属性，因此这里以外层为准。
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

        // 由 Runtime 内部 HttpCommand 构造的 HTTP 推送不会把原始 `protocoltype` 放进
        // HTTP 请求头，但会在表单级的 `extFields` 中保留所有 CloudEvent 扩展属性（包含
        // `protocoltype`）。因此必须先检查 `extFields`，再回退到默认的原生消息格式。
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
                // 负载本身也可能恰好是一个嵌套的 CloudEvent，不能把它误当成缺失的外层信封。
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

    /// 将推送体直接解码为 [`EventMeshMessage`]。
    ///
    /// 该方法会显式按原生消息格式解析；如需根据请求头和元数据自动识别协议类型，请使用
    /// [`Self::to_message`]。
    ///
    /// `content` 字段**始终**被视为业务负载——Runtime 放入的是原始用户数据，而非序列化后的
    /// `EventMeshMessage`。消息元数据（`topic`、`bizseqno`、`uniqueId`、`extFields`）均从
    /// 表单顶层字段提取。如果 `bizseqno` 缺失或为空白，会按顺序回退到 `extFields.bizseqno`
    /// 和 `extFields.seqnum` 中的首个非空值。线协议中的 TTL 会被提取到专用的 TTL 字段并从
    /// 属性集中移除；若该值存在但无法解析为 `i64`，则会直接报错。
    ///
    /// 只有在 Runtime 将 `datacontenttype` 写入 `extFields` 时，才能还原消息的内容类型。
    /// 使用 RocketMQ 存储时，Runtime 在原生 HTTP 回调中可能会省略该字段（HTTP 请求本身的
    /// `Content-Type` 只描述外层表单，而非业务负载）。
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
    // cloudevents-sdk 0.9 会把缺失媒体类型或 application/json-seq 这类前缀误判为 JSON。
    // 这里先临时替换成明确的媒体类型以套用本 SDK 的 JSON 判定规则，反序列化后再还原原始标签。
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

// ---------- 编码辅助函数（生产者侧） ----------

/// 构造 HTTP 请求头。
///
/// 客户端身份字段（`env`、`idc`、`sys`、`pid`、`ip`、`username`、`passwd`、`language`
/// 以及可选的 `token`）均通过 HTTP 请求头传递，与 Java SDK 的
/// `EventMeshMessageProducer.buildCommonPostParam` /
/// `EventMeshHttpConsumer.buildCommonRequestParam` 以及 Runtime 的
/// `ProtocolKey.ClientInstanceKey` 解析逻辑保持一致。Runtime 只从请求头读取身份信息，
/// 不会从表单体中读取。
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

/// 将 [`EventMeshMessage`] 编码为发布请求所需的 form-urlencoded 表单字段。
///
/// 身份信息**不会**包含在这里，而是通过 [`build_headers`] 放入 HTTP 请求头。
/// 表单体只携带消息本身字段（`producergroup`、`topic`、`content`、`ttl`、`bizseqno`、
/// `uniqueid`），与 Java 侧的 `SendMessageRequestBody` 对应。
pub fn encode_publish(
    msg: EventMeshMessage,
    producer_group: &str,
) -> Result<Vec<(String, String)>> {
    // 与 Rust gRPC 编解码器保持一致的默认出站 TTL。Java HTTP SDK 会将未设置的 TTL 留空，
    // 交由 Runtime 补默认值。
    let ttl = msg.ttl.unwrap_or(i64::from(DEFAULT_MESSAGE_TTL));
    // Runtime 的 code-header 发布处理器（MSG_SEND_ASYNC / MSG_SEND_SYNC）要求
    // `bizseqno` 和 `uniqueid` 不能为空，缺失任一字段都会返回 EVENTMESH_PROTOCOL_BODY_ERR。
    // 这里沿用 gRPC 编解码器与 Java CloudEventProducer 的做法：调用方未提供时自动生成。
    let mut fields = vec![
        ("producergroup".into(), producer_group.to_owned()),
        ("topic".into(), msg.topic),
        ("content".into(), msg.content),
        ("ttl".into(), ttl.to_string()),
        ("bizseqno".into(), id_or_generate(msg.biz_seq_no)),
        ("uniqueid".into(), id_or_generate(msg.unique_id)),
    ];
    // 只有业务扩展属性和显式映射的负载元数据才写入 extFields。
    // Java 侧会在解析完当前请求头之后再合并该映射表。
    let mut extensions = msg.props;
    extensions.retain(|key, _| !crate::common::metadata::is_reserved_property(key));
    if let Some(content_type) = msg.data_content_type {
        extensions.insert("datacontenttype".into(), content_type);
    }
    if !extensions.is_empty() {
        fields.push(("extFields".into(), serde_json::to_string(&extensions)?));
    }
    Ok(fields)
}

// Runtime 1.12 使用的 cloudevents-json-jackson 3.0.0 在匹配 JSON 媒体类型时区分大小写，
// 且只接受 "+json" 前缀中全为英文字母的写法。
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

/// 将 CloudEvent 直接编码为 HTTP 传输信封。
///
/// Java Runtime 的 CloudEvents 解析器从 HTTP 请求头读取身份信息，从表单读取生产者组，
/// 再从 JSON 事件本身读取消息元数据。额外写入原生消息表单字段只会多出一套无用的 ID 和 TTL。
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
            // 否则 Jackson 会拒绝 JSON 对象并剥离 JSON 字符串的引号。
            // 转为二进制后交给事件对应的 specversion 自动选择 Base64 编码方式。
            event.set_data_unchecked(cloudevents::Data::Binary(serde_json::to_vec(value)?));
        }
    }
    Ok(vec![
        ("producergroup".into(), producer_group.to_string()),
        ("content".into(), serde_json::to_string(&event)?),
    ])
}

/// 编码订阅请求表单字段。
pub fn encode_subscribe(
    items: &[Subscription],
    url: &str,
    consumer_group: &str,
) -> Result<Vec<(String, String)>> {
    Ok(vec![
        ("consumerGroup".into(), consumer_group.to_string()),
        ("topic".into(), serde_json::to_string(items)?),
        ("url".into(), url.to_string()),
    ])
}

/// 编码退订请求表单字段。
pub fn encode_unsubscribe(
    topics: &[&str],
    url: &str,
    consumer_group: &str,
) -> Result<Vec<(String, String)>> {
    Ok(vec![
        ("consumerGroup".into(), consumer_group.to_string()),
        ("topic".into(), serde_json::to_string(topics)?),
        ("url".into(), url.to_string()),
    ])
}

/// 编码心跳请求表单字段。
pub(super) fn encode_heartbeat<'a>(
    topics: impl Iterator<Item = &'a str>,
    url: &str,
    consumer_group: &str,
) -> Result<Vec<(String, String)>> {
    use crate::model::HeartbeatItem;

    let entities: Vec<_> = topics.map(|topic| HeartbeatItem { topic, url }).collect();
    Ok(vec![
        ("consumerGroup".into(), consumer_group.to_string()),
        ("clientType".into(), "2".into()), // 2 表示 SUB（订阅者）
        (
            "heartbeatEntities".into(),
            serde_json::to_string(&entities)?,
        ),
    ])
}

/// 解析 Runtime 返回的响应对象，将 JSON 语法错误与协议错误（例如缺失 `retCode` 或类型
/// 非整数）区分开来。
pub fn parse_response(body: &str) -> Result<PublishResponse> {
    let message = match serde_json::from_str::<EventMeshRetObj>(body) {
        // Serde 默认也允许用位置数组形式反序列化结构体，这里显式要求必须是 JSON 对象。
        Ok(obj) if body.trim_start().starts_with('{') => return Ok(obj.into()),
        Ok(_) => "expected a Runtime response object with retCode".into(),
        Err(error) => {
            // 字段类型不匹配可能先于后续语法错误被报出。这里只校验 JSON 语法本身，
            // 避免重复转换超大数字。
            serde_json::from_str::<serde::de::IgnoredAny>(body)?;
            format!("invalid Runtime response: {error}")
        }
    };
    Err(Error::Protocol {
        transport: "http",
        message,
    })
}

/// 将 Webhook 推送的 form-urlencoded 请求体解析为结构体字段。
///
/// 若百分号编码解码后包含非法 UTF-8 字节，则返回 [`Error::Protocol`]。
pub fn parse_push_body(body: &str) -> Result<PushMessageRequestBody> {
    // serde_urlencoded 遇到非法 UTF-8 时会静默替换。由于表单分隔符和 '+' 都是 ASCII，
    // 对整个解码后的字节流做一次 UTF-8 校验就足够了。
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
