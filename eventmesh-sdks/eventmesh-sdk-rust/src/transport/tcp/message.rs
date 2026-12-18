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

//! TCP `Package` 构造与编解码辅助函数（对应 Java 的 `MessageUtils`）。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::common::metadata::MSG_TYPE;
use crate::common::ProtocolKey;
use crate::error::{Error, Result};
use crate::message::Message;
use crate::model::{EventMeshMessage, EventMeshProtocolType, PublishResponse};
use crate::subscription::Subscription as TopicSubscription;
use crate::transport::metadata::SEQNUM_FIRST;

use super::frame::{Command, Header, Package, PackageBody, Subscription, UserAgent};

const EM_MESSAGE_PROTOCOL: &str = EventMeshProtocolType::EventMeshMessage.as_str();
const CLOUD_EVENTS_PROTOCOL: &str = EventMeshProtocolType::CloudEvents.as_str();
const PROTOCOL_DESC_TCP: &str = "tcp";
#[cfg(feature = "cloud_events")]
const REQUIRED_CE_DATA_CONTENT_TYPE: &str = "application/cloudevents+json";

/// `eventmeshmessage` 协议在 TCP 线上的帧体格式。
///
/// 对应 `org.apache.eventmesh.common.protocol.tcp.EventMeshMessage`
/// （注意不是 `org.apache.eventmesh.common.EventMeshMessage`）。Java Runtime 的 TCP
/// codec 会按该类的字段名 `topic`、`properties`、`headers`、`body` 进行 JSON 编解码。
///
/// 而 SDK 面向用户的 [`EventMeshMessage`] 使用了不同的字段名（`content`、`props`），
/// 这个结构体负责在两者之间做桥接，确保消息能正确往返 Java 服务端。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TcpWireMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topic: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    properties: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    body: Option<String>,
}

impl TcpWireMessage {
    fn from_native(msg: EventMeshMessage, cmd: Command) -> Self {
        let mut properties = msg.props;
        // 发起新操作时只保留用户显式设置的 msgtype；
        // 回复消息则统一使用当前请求继承下来的路由元数据（含它的 msgtype）。
        properties.retain(|key, _| {
            !crate::common::metadata::is_reserved_property(key)
                || (cmd != Command::ResponseToServer && key == MSG_TYPE)
        });
        if cmd == Command::ResponseToServer {
            if let Some(context) = msg.delivery_context {
                properties.extend(context.into_reply_attributes());
            }
        }
        if let Some(ttl) = msg.ttl {
            properties.insert("ttl".into(), ttl.to_string());
        }
        // RocketMQ 会拒绝空白的用户属性；因此缺失或全空白的 ID 在 header 和 body 两处都省去，
        // 但对调用方传入的非空白标识符不做 trim，原样保留。
        for (key, id) in [("seqnum", msg.biz_seq_no), ("uniqueid", msg.unique_id)] {
            if let Some(id) = id.filter(|value| !value.trim().is_empty()) {
                properties.insert(key.into(), id);
            }
        }
        let mut headers = HashMap::new();
        if let Some(content_type) = msg.data_content_type {
            headers.insert("datacontenttype".into(), content_type);
        }
        Self {
            topic: Some(msg.topic),
            properties,
            headers,
            body: Some(msg.content),
        }
    }
}

impl TryFrom<TcpWireMessage> for EventMeshMessage {
    type Error = crate::Error;

    fn try_from(wire: TcpWireMessage) -> Result<Self> {
        // 先汇总所有线协议属性，再拆分成原生业务字段、业务自定义属性以及只读的投递上下文。
        let mut props = wire.properties;
        for (k, v) in wire.headers {
            props.entry(k).or_insert(v);
        }
        let message = EventMeshMessage::new(
            wire.topic
                .ok_or_else(|| Error::InvalidMessage("topic is required".into()))?,
            wire.body
                .ok_or_else(|| Error::InvalidMessage("content is required".into()))?,
        )?;
        crate::transport::decode_native_message(message, props, SEQNUM_FIRST)
    }
}

/// 构造一个带随机 UUID 序列号的 [`Package`]。
/// Java 侧不仅会在 RPC 响应中回显这个不透明序列号，还会把它用作原生消息转为 CloudEvent 时的 ID
/// （跨客户端共用同一个 source）。
pub fn package(cmd: Command) -> Package {
    Package::new(Header::new(cmd, uuid::Uuid::new_v4().to_string()))
}

/// Runtime 的 `MessageAckProcessor` 只需要在原 socket 上收到命令和序列号即可。
/// 如果把完整消息体原样回显回去，反而可能撑爆单帧长度上限。
pub(super) fn delivery_ack(cmd: Command, seq: Option<String>) -> Package {
    Package::new(Header::with_optional_seq(cmd, seq))
}

/// 为控制类响应保留原始帧内容，包括 `SERVER_GOODBYE_REQUEST` 可能缺失的 `seq`。
pub(super) fn echo_response(cmd: Command, mut package: Package) -> Package {
    package.header.cmd = cmd;
    package.header.desc = None;
    package
}

// ---------------------------------------------------------------------------
// 控制面帧构造器
// ---------------------------------------------------------------------------

/// 构造携带 `UserAgent` 帧体的 `HELLO_REQUEST`。
pub fn hello(user_agent: &UserAgent) -> Package {
    package(Command::HelloRequest).with_body(PackageBody::UserAgent(Box::new(user_agent.clone())))
}

/// 服务端有可能在发出 `HELLO_RESPONSE` 之前，就先对已注册会话下发重定向指令。
pub(super) fn redirect_error(body: PackageBody) -> Option<Error> {
    match body {
        PackageBody::RedirectInfo(info) if !info.ip.trim().is_empty() && info.port != 0 => {
            Some(Error::TcpRedirect {
                ip: info.ip,
                port: info.port,
            })
        }
        _ => None,
    }
}

/// 构造 `HEARTBEAT_REQUEST`（无帧体）。
pub fn heartbeat() -> Package {
    package(Command::HeartbeatRequest)
}

/// 构造 `CLIENT_GOODBYE_REQUEST`（无帧体）。
pub fn goodbye() -> Package {
    package(Command::ClientGoodbyeRequest)
}

/// 构造 `LISTEN_REQUEST`（无帧体）。
pub fn listen() -> Package {
    package(Command::ListenRequest)
}

/// 构造携带 `Subscription` 帧体的 `SUBSCRIBE_REQUEST`（单条订阅）。
pub fn subscribe(items: &[TopicSubscription]) -> Package {
    let sub = Subscription::new(items.to_vec());
    package(Command::SubscribeRequest).with_body(PackageBody::Subscription(sub))
}

/// 构造无帧体的 `UNSUBSCRIBE_REQUEST`，与 Java 侧整会话退订语义保持一致。
pub fn unsubscribe() -> Package {
    package(Command::UnsubscribeRequest)
}

// ---------------------------------------------------------------------------
// 业务消息帧构造器
// ---------------------------------------------------------------------------

/// 所有业务出站消息（含 handler 的回复）共用同一套内容大小限制检查；
/// 控制帧和投递 ACK 不走 Runtime 的这项校验。
pub(super) fn encode_outbound(
    message: Message,
    cmd: Command,
    max_event_size: Option<usize>,
) -> Result<Package> {
    match message {
        Message::EventMesh(native) => {
            if cmd == Command::ResponseToServer {
                // RocketMQ 会拒绝 0 字节消息体；回复允许只包含空白字符，也保留继承自请求的 TTL。
                if native.content().is_empty() {
                    return Err(Error::InvalidMessage(
                        "TCP reply content must not be empty".into(),
                    ));
                }
            } else {
                crate::transport::validation::validate_nonempty_publish(&native)?;
            }
            if let Some(limit) = max_event_size {
                check_content_size(native.content(), limit)?;
            }
            build_message_package(native, cmd)
        }
        #[cfg(feature = "cloud_events")]
        Message::CloudEvent(event) => encode_cloud_event(event, cmd, max_event_size),
    }
}

/// Runtime 的 `MessageTransferProcessor` 按解码后字符串的 Java `String.length()`（UTF-16 码元数）校验长度。
fn check_content_size(content: &str, limit: usize) -> Result<()> {
    let size = content.encode_utf16().count();
    if size > limit {
        return Err(Error::InvalidArgument(format!(
            "TCP content length {size} exceeds configured maxEventSize {limit} (UTF-16 code units)"
        )));
    }
    Ok(())
}

/// 将 [`EventMeshMessage`] 按指定命令封装为 [`Package`]。
///
/// 会写入 `protocoltype`/`protocolversion`/`protocoldesc` 帧头属性，
/// 告知服务端按何种协议反序列化帧体。
///
/// 若消息无法序列化，会返回 [`crate::error::Error::Codec`]，绝不会悄悄发一个空帧体。
/// 仅适用于 Producer 的校验放在发布入口处执行：本编码器同样服务于 handler 回复，
/// 需要原样保留回调内容和请求元数据。
pub fn build_message_package(msg: EventMeshMessage, cmd: Command) -> Result<Package> {
    let mut pkg = package(cmd);
    pkg.header
        .set_property(ProtocolKey::PROTOCOL_TYPE, EM_MESSAGE_PROTOCOL);
    pkg.header
        .set_property(ProtocolKey::PROTOCOL_VERSION, "1.0");
    pkg.header
        .set_property(ProtocolKey::PROTOCOL_DESC, PROTOCOL_DESC_TCP);

    // 按 TCP 线协议格式（`org.apache.eventmesh.common.protocol.tcp.EventMeshMessage`）
    // 序列化消息体，其字段名是 `body`/`properties`，而不是 SDK 侧的 `content`/`props`。
    let mut wire = TcpWireMessage::from_native(msg, cmd);
    for key in wire.properties.keys() {
        crate::transport::validate_extension_name(key)?;
    }
    let json = serde_json::to_string(&wire)?;
    pkg.body = PackageBody::Text(json);

    // 序列化完 body 后，将路由相关字段同步写入帧头属性。
    for key in ["seqnum", "uniqueid", "ttl"] {
        if let Some(value) = wire.properties.remove(key) {
            pkg.header.set_property(key, value);
        }
    }
    Ok(pkg)
}

/// 将服务端返回的 ACK [`Package`] 转换为 [`PublishResponse`]。
///
/// Java Runtime 把 ACK 结果直接写在 `Header` 专用的 `code`（`OPStatus` 枚举值：
/// `0 = SUCCESS`、`1 = FAIL`、`2 = ACL_FAIL`、`3 = TPS_OVERLOAD`）和 `desc` 字段里。
/// 服务端各处理器（`MessageTransferProcessor`、`SubscribeProcessor`、`UnSubscribeProcessor`）
/// 都是通过 `new Header(replyCmd, OPStatus.<status>.getCode(), desc, seq)` 构造响应的。
/// 如果去读 `header.properties["statuscode"]` 永远只会拿到 `None`（服务端根本不填它），
/// 从而把所有服务端失败都误判成成功。
pub fn response_from_pkg(pkg: &Package) -> PublishResponse {
    PublishResponse::new(
        "tcp",
        Some(i64::from(pkg.header.code)),
        pkg.header.desc.clone(),
        None,
    )
}

/// 在途发布操作期间保留的消息身份标识。
/// dispatcher 已经按 ACK 帧头里的 `seq` 做过匹配，对于原生消息来说 `seq` 同时也是事件 ID。
pub(super) enum PublishIdentity {
    Native,
    #[cfg(feature = "cloud_events")]
    CloudEvent {
        source: String,
        id: String,
    },
}

impl From<&Message> for PublishIdentity {
    fn from(message: &Message) -> Self {
        match message {
            Message::EventMesh(_) => Self::Native,
            #[cfg(feature = "cloud_events")]
            Message::CloudEvent(event) => {
                use cloudevents::AttributesReader;
                Self::CloudEvent {
                    source: event.source().to_owned(),
                    id: event.id().to_owned(),
                }
            }
        }
    }
}

impl PublishIdentity {
    /// Java 侧并发回调有可能把一次发布的 header 错配到另一条事件的 body 上；
    /// 无论服务端返回成功还是拒绝，只要 Jackson 回显了身份字段就一并校验。
    pub(super) fn check_ack(&self, pkg: &Package) -> Result<()> {
        #[derive(Deserialize, Default)]
        #[serde(default)]
        struct Echo {
            id: serde_json::Value,
            #[cfg(feature = "cloud_events")]
            source: serde_json::Value,
        }

        fn nonblank(value: &serde_json::Value) -> Option<&str> {
            value.as_str().filter(|s| !s.trim().is_empty())
        }

        // 较老版本的服务端可能不回显事件体；另外 serde 反序列化结构体时也会接受 JSON 数组，
        // 所以这里显式要求必须是 JSON 对象。
        let PackageBody::Text(body) = &pkg.body else {
            return Ok(());
        };
        if !body.trim_start().starts_with('{') {
            return Ok(());
        }
        let echo: Echo = match serde_json::from_str(body) {
            Ok(echo) => echo,
            // 重复出现的身份字段存在二义性；如果当成“未回显”跳过，
            // 还会连带漏掉另一个字段不匹配的问题。
            Err(error) if error.is_data() => {
                return Err(Error::Protocol {
                    transport: "tcp",
                    message: "ambiguous publish ACK identity, delivery outcome is uncertain".into(),
                });
            }
            Err(_) => return Ok(()),
        };
        let mismatch = match self {
            Self::Native => {
                nonblank(&echo.id).is_some_and(|id| Some(id) != pkg.header.seq.as_deref())
            }
            #[cfg(feature = "cloud_events")]
            Self::CloudEvent { source, id } => {
                nonblank(&echo.id).is_some_and(|value| value != id)
                    || nonblank(&echo.source).is_some_and(|value| value != source)
            }
        };
        if mismatch {
            return Err(Error::Protocol {
                transport: "tcp",
                message: "publish ACK event identity mismatch, delivery outcome is uncertain"
                    .into(),
            });
        }
        Ok(())
    }
}

/// 订阅变更期间只提取路由 topic 字段，暂缓的投递在真正进入 handler 前仍保留原始字节。
pub(super) fn delivery_topic(pkg: &Package) -> Option<String> {
    #[derive(Deserialize)]
    struct Native {
        topic: String,
    }
    #[derive(Deserialize)]
    struct CloudEvent {
        subject: String,
    }

    let bytes = match &pkg.body {
        PackageBody::Text(text) => text.as_bytes(),
        PackageBody::Bytes(bytes) => bytes,
        _ => return None,
    };
    match pkg.header.get_string_property(ProtocolKey::PROTOCOL_TYPE) {
        Some(EM_MESSAGE_PROTOCOL) => Some(serde_json::from_slice::<Native>(bytes).ok()?.topic),
        Some(CLOUD_EVENTS_PROTOCOL) => {
            Some(serde_json::from_slice::<CloudEvent>(bytes).ok()?.subject)
        }
        _ => None,
    }
}

/// 按发送方声明的协议方言解码业务帧；控制帧不要求 `protocoltype`，不会经过这里。
pub(crate) fn decode_message(pkg: &Package) -> Result<Message> {
    // Runtime 可能只带原始命令、错误码和描述来上报一次失败推送，
    // 因此先检查状态码，再去要求协议方言。
    response_from_pkg(pkg).ensure_success("TCP operation failed")?;
    match pkg.header.get_string_property(ProtocolKey::PROTOCOL_TYPE) {
        Some(EM_MESSAGE_PROTOCOL) => {
            let mut message = parse_message(&pkg.body)?;
            if let Some(context) = message.delivery_context.as_mut() {
                for (key, value) in &pkg.header.properties {
                    context.insert_missing(
                        key,
                        value
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| value.to_string()),
                    );
                }
            }
            Ok(Message::EventMesh(message))
        }
        #[cfg(feature = "cloud_events")]
        Some(CLOUD_EVENTS_PROTOCOL) => parse_cloud_event(&pkg.body).map(Message::CloudEvent),
        #[cfg(not(feature = "cloud_events"))]
        Some(CLOUD_EVENTS_PROTOCOL) => Err(Error::Unsupported(
            "received a CloudEvent without the 'cloud_events' feature enabled".into(),
        )),
        Some(protocol) => Err(Error::Protocol {
            transport: "tcp",
            message: format!("unsupported protocoltype {protocol:?}"),
        }),
        None => Err(Error::Protocol {
            transport: "tcp",
            message: "missing or non-string protocoltype on TCP business frame".into(),
        }),
    }
}

/// 将 JSON 解析错误与解码后的原生消息字段校验错误区分开来。
pub fn parse_message(body: &PackageBody) -> Result<EventMeshMessage> {
    let PackageBody::Text(text) = body else {
        return Err(Error::InvalidMessage(
            "expected a UTF-8 JSON body for a TCP EventMesh message".into(),
        ));
    };
    EventMeshMessage::try_from(serde_json::from_str::<TcpWireMessage>(text)?)
}

// ---------------------------------------------------------------------------
// CloudEvents 线协议支持
// ---------------------------------------------------------------------------

/// 判断该包是否为 CloudEvents；若是，帧编码器会直接按原样写出其 JSON 字节。
pub fn is_cloudevents(pkg: &Package) -> bool {
    pkg.header.get_string_property(ProtocolKey::PROTOCOL_TYPE) == Some(CLOUD_EVENTS_PROTOCOL)
}

/// 将原生 [`cloudevents::Event`] 按 CloudEvents JSON 线协议格式
/// （`application/cloudevents+json`）封装为指定命令的 [`Package`]。
///
/// 会设置 `protocoltype=cloudevents`、`protocolversion=<event.specversion>`、
/// `protocoldesc=tcp`，让 Java Runtime 的 codec 直接原样透传帧体字节，
/// 而不是再经过 Jackson 二次序列化。
///
/// # `datacontenttype` 要求
///
/// CloudEvent 的 `datacontenttype` **必须**设为 `application/cloudevents+json`。
/// Java Runtime 下行路径中的 `CloudEventsProtocolAdaptor.fromCloudEvent` 会通过
/// `EventFormatProvider.resolveFormat(dataContentType)` 查找对应的 CloudEvents
/// `EventFormat` 序列化器，而其中只注册了 `application/cloudevents+json`。如果填成其他值
/// （如 `application/json`、`text/plain`），`resolveFormat()` 会返回 null，导致 Runtime
/// 在推送给 TCP Consumer 前就投递失败；Java TCP SDK 在上行路径同样会做这次查找并在发送前报错。
///
/// 这是 EventMesh TCP 已知的兼容性约束。Java 示例都是显式设置
/// `datacontenttype = application/cloudevents+json`，Java SDK 也不会自动改写该字段。
///
/// 本函数对应 Java 的 `MessageUtils.buildPackage(cloudEvent, command)`：
/// 先通过 `cloudevents` crate 的 serde 实现序列化为 JSON（等价于 Java 的 `EventFormat.serialize`），
/// 再把字节放进 [`PackageBody::Bytes`]。TCP codec 识别到 `cloudevents` 协议类型后，
/// 会直接写出原始字节而不再套一层 JSON 编码。
#[cfg(feature = "cloud_events")]
fn encode_cloud_event(
    event: cloudevents::Event,
    cmd: Command,
    max_event_size: Option<usize>,
) -> Result<Package> {
    use cloudevents::AttributesReader;

    validate_cloud_event(&event)?;
    let mut pkg = package(cmd);
    pkg.header
        .set_property(ProtocolKey::PROTOCOL_TYPE, CLOUD_EVENTS_PROTOCOL);
    pkg.header
        .set_property(ProtocolKey::PROTOCOL_VERSION, event.specversion().as_str());
    pkg.header
        .set_property(ProtocolKey::PROTOCOL_DESC, PROTOCOL_DESC_TCP);

    // 将 CloudEvent 序列化为标准 CloudEvents JSON（application/cloudevents+json）。
    // cloudevents crate 的 serde 输出与 Java Runtime 解码时
    // `EventFormatProvider.resolveFormat(JsonFormat.CONTENT_TYPE)` 期望的格式一致。
    // Java TCP 调用方会在事件本身上设置 msgtype（例如 "persistent"）；
    // 如果是回复帧，其路由元数据此前已经从当前请求还原好了。
    let mut outbound = crate::transport::metadata::outbound_cloud_event(event, |key| {
        cmd == Command::ResponseToServer || key == MSG_TYPE
    })?;
    // Java SessionSender 只会在 Request/Reply 请求路径上对 ttl 做 Long.parseLong((String) ttl)。
    if cmd == Command::RequestToServer {
        use cloudevents::event::ExtensionValue;

        match outbound.extension("ttl") {
            None => {}
            Some(ExtensionValue::Integer(ttl)) => {
                outbound.set_extension("ttl", ttl.to_string());
            }
            Some(ExtensionValue::String(ttl)) if ttl.parse::<i64>().is_ok() => {}
            Some(_) => {
                return Err(Error::InvalidMessage(
                    "TCP CloudEvent request ttl must be an integer number of milliseconds fitting in i64".into(),
                ));
            }
        }
    }
    crate::transport::validation::prepare_structured_event(&mut outbound)?;
    // JsonCloudEventData.toBytes() 会输出紧凑格式 JSON（包含 JSON 字符串外层的双引号），
    // 因此要在把文本/字节负载规范化后再测量长度。
    if let (Some(limit), Some(cloudevents::Data::Json(data))) = (max_event_size, outbound.data()) {
        check_content_size(&serde_json::to_string(data)?, limit)?;
    }
    let json = serde_json::to_vec(&outbound)?;
    pkg.body = PackageBody::Bytes(json);

    Ok(pkg)
}

#[cfg(feature = "cloud_events")]
fn validate_cloud_event(event: &cloudevents::Event) -> Result<()> {
    use cloudevents::AttributesReader;

    match event.datacontenttype() {
        Some(REQUIRED_CE_DATA_CONTENT_TYPE) => {}
        Some(other) => {
            return Err(Error::InvalidMessage(format!(
                "TCP transport requires datacontenttype = \"{REQUIRED_CE_DATA_CONTENT_TYPE}\", \
             got \"{other}\" — the EventMesh Java TCP codec cannot serialize other values"
            )))
        }
        None => {
            return Err(Error::InvalidMessage(format!(
                "TCP transport requires datacontenttype = \"{REQUIRED_CE_DATA_CONTENT_TYPE}\", \
             but none is set — the EventMesh Java TCP codec requires it as a serializer selector"
            )))
        }
    }
    // 哪怕是 RESPONSE_TO_SERVER，Runtime 在路由到回复 topic 之前也会先读取 data 并按 subject
    // 索引会话的发送 topic，因此 subject 和 data 都不能为空。
    if event
        .subject()
        .is_none_or(|subject| subject.trim().is_empty())
    {
        return Err(Error::InvalidMessage(
            "TCP CloudEvent subject is required".into(),
        ));
    }
    if event.data().is_none() {
        return Err(Error::InvalidMessage(
            "TCP CloudEvent data is required".into(),
        ));
    }
    Ok(())
}

/// 将 CloudEvents 帧体（[`PackageBody::Text`] 或 [`PackageBody::Bytes`]）
/// 反序列化回原生 [`cloudevents::Event`]。
///
/// 线上收到的 CloudEvents 帧体通常会以 JSON 字符串形式装在 `Text` 中（因为 codec 会把合法 UTF-8
/// 帧体解成字符串）。本函数是 [`encode_cloud_event`] 的逆过程。
#[cfg(feature = "cloud_events")]
pub fn parse_cloud_event(body: &PackageBody) -> Result<cloudevents::Event> {
    let bytes = match body {
        PackageBody::Text(s) => s.as_bytes(),
        PackageBody::Bytes(b) => b.as_slice(),
        _ => {
            return Err(Error::InvalidMessage(
                "expected a TCP CloudEvent JSON body".into(),
            ))
        }
    };
    Ok(crate::transport::metadata::sanitize_cloud_event(
        serde_json::from_slice(bytes)?,
    ))
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "cloud_events"))]
pub(crate) use tests::build_cloud_event_package;
