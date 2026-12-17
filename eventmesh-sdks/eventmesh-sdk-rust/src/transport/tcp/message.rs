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

//! Package construction helpers (mirrors Java `MessageUtils`).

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

/// The TCP wire-format body for `eventmeshmessage` protocol messages.
///
/// This mirrors `org.apache.eventmesh.common.protocol.tcp.EventMeshMessage`
/// (NOT `org.apache.eventmesh.common.EventMeshMessage`). The Java runtime's
/// TCP codec serializes/deserializes the package body as JSON using this class's
/// field names: `topic`, `properties`, `headers`, `body`.
///
/// The SDK's user-facing [`EventMeshMessage`] uses different field names
/// (`content`, `props`). This struct bridges the two so that messages round-trip
/// correctly through the Java server.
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
        // A new operation keeps only an explicit msgtype. Replies use
        // the current request's routing metadata, including its msgtype.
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
        // RocketMQ rejects blank user properties. Omit absent IDs in both
        // wire locations without trimming a caller's nonblank identifier.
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
        // Collect wire attributes before separating business fields, business
        // properties, and the read-only delivery context.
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

/// Java echoes this opaque sequence in RPC responses and also uses it as
/// the native message's CloudEvent ID with a shared source across clients.
pub fn package(cmd: Command) -> Package {
    Package::new(Header::new(cmd, uuid::Uuid::new_v4().to_string()))
}

/// Runtime's MessageAckProcessor needs only the command and sequence on the
/// original socket. Echoing a full-size payload can exceed the frame limit.
pub(super) fn delivery_ack(cmd: Command, seq: Option<String>) -> Package {
    Package::new(Header::with_optional_seq(cmd, seq))
}

/// Preserve the original frame for control responses, including an absent
/// sequence on `SERVER_GOODBYE_REQUEST`.
pub(super) fn echo_response(cmd: Command, mut package: Package) -> Package {
    package.header.cmd = cmd;
    package.header.desc = None;
    package
}

// ---------------------------------------------------------------------------
// Control-plane builders
// ---------------------------------------------------------------------------

/// HELLO_REQUEST with a `UserAgent` body.
pub fn hello(user_agent: &UserAgent) -> Package {
    package(Command::HelloRequest).with_body(PackageBody::UserAgent(Box::new(user_agent.clone())))
}

/// The server can redirect a registered session before HELLO_RESPONSE arrives.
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

/// HEARTBEAT_REQUEST (no body).
pub fn heartbeat() -> Package {
    package(Command::HeartbeatRequest)
}

/// CLIENT_GOODBYE_REQUEST (no body).
pub fn goodbye() -> Package {
    package(Command::ClientGoodbyeRequest)
}

/// LISTEN_REQUEST (no body).
pub fn listen() -> Package {
    package(Command::ListenRequest)
}

/// SUBSCRIBE_REQUEST with a single-item `Subscription` body.
pub fn subscribe(items: &[TopicSubscription]) -> Package {
    let sub = Subscription::new(items.to_vec());
    package(Command::SubscribeRequest).with_body(PackageBody::Subscription(sub))
}

/// UNSUBSCRIBE_REQUEST without a body, matching Java session-wide unsubscribe.
pub fn unsubscribe() -> Package {
    package(Command::UnsubscribeRequest)
}

// ---------------------------------------------------------------------------
// User-message builders
// ---------------------------------------------------------------------------

/// All business writes, including handler replies, share the content limit.
/// Control frames and delivery ACKs bypass this Runtime check.
pub(super) fn encode_outbound(
    message: Message,
    cmd: Command,
    max_event_size: Option<usize>,
) -> Result<Package> {
    match message {
        Message::EventMesh(native) => {
            if cmd == Command::ResponseToServer {
                // RocketMQ rejects a zero-byte body. Preserve whitespace and
                // inherited request TTLs, which are valid for replies.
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

/// MessageTransferProcessor checks Java String.length() on the decoded data.
fn check_content_size(content: &str, limit: usize) -> Result<()> {
    let size = content.encode_utf16().count();
    if size > limit {
        return Err(Error::InvalidArgument(format!(
            "TCP content length {size} exceeds configured maxEventSize {limit} (UTF-16 code units)"
        )));
    }
    Ok(())
}

/// Wrap an [`EventMeshMessage`] into a [`Package`] with the given command.
///
/// Sets the `protocoltype`/`protocolversion`/`protocoldesc` header properties
/// so the server knows how to deserialize the body.
///
/// Returns a [`crate::error::Error::Codec`] if the message cannot be
/// serialized — never silently sends an empty body.
/// Producer-only validation belongs at the publishing operation: this encoder
/// also handles replies, which preserve callback content and request metadata.
pub fn build_message_package(msg: EventMeshMessage, cmd: Command) -> Result<Package> {
    let mut pkg = package(cmd);
    pkg.header
        .set_property(ProtocolKey::PROTOCOL_TYPE, EM_MESSAGE_PROTOCOL);
    pkg.header
        .set_property(ProtocolKey::PROTOCOL_VERSION, "1.0");
    pkg.header
        .set_property(ProtocolKey::PROTOCOL_DESC, PROTOCOL_DESC_TCP);

    // Serialize the message body using the TCP wire format
    // (`org.apache.eventmesh.common.protocol.tcp.EventMeshMessage`), which uses
    // `body`/`properties` — NOT the SDK's `content`/`props` field names.
    let mut wire = TcpWireMessage::from_native(msg, cmd);
    for key in wire.properties.keys() {
        crate::transport::validate_extension_name(key)?;
    }
    let json = serde_json::to_string(&wire)?;
    pkg.body = PackageBody::Text(json);

    // After serialization, move the routing fields into the frame header.
    for key in ["seqnum", "uniqueid", "ttl"] {
        if let Some(value) = wire.properties.remove(key) {
            pkg.header.set_property(key, value);
        }
    }
    Ok(pkg)
}

/// Convert a server ACK [`Package`] into a [`PublishResponse`].
///
/// The Java runtime encodes the ACK result in the `Header`'s dedicated `code`
/// (an `OPStatus` value: `0 = SUCCESS`, `1 = FAIL`, `2 = ACL_FAIL`,
/// `3 = TPS_OVERLOAD`) and `desc` fields. The reply processors
/// (`MessageTransferProcessor`, `SubscribeProcessor`, `UnSubscribeProcessor`)
/// build responses via `new Header(replyCmd, OPStatus.<status>.getCode(), desc,
/// seq)`. Reading from `header.properties["statuscode"]` always yields `None`
/// (the server never populates it) and would mask every server-side failure as
/// a success.
pub fn response_from_pkg(pkg: &Package) -> PublishResponse {
    PublishResponse::new(
        "tcp",
        Some(i64::from(pkg.header.code)),
        pkg.header.desc.clone(),
        None,
    )
}

/// Identity retained while a publish is in flight. The dispatcher already
/// matches the ACK header sequence, which is also the native event ID.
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
    /// Concurrent Java callbacks can pair one publish's header with another
    /// event. Check whichever fields Jackson echoed, even on a rejection.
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

        // Older peers may omit the event. Serde also accepts positional
        // arrays for structs, so explicitly require a JSON object.
        let PackageBody::Text(body) = &pkg.body else {
            return Ok(());
        };
        if !body.trim_start().starts_with('{') {
            return Ok(());
        }
        let echo: Echo = match serde_json::from_str(body) {
            Ok(echo) => echo,
            // Duplicate identity fields are ambiguous. Treating them as an
            // absent echo would also hide a mismatch in the other field.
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

/// During a subscription change, inspect only the routing field. Deferred
/// deliveries retain their original bytes until the handler can run.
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

/// Decode a business frame using the dialect advertised by the sender.
/// Control frames do not require a protocol type and bypass this decoder.
pub(crate) fn decode_message(pkg: &Package) -> Result<Message> {
    // Runtime can signal a failed push with only the original command,
    // status and description. Check that status before requiring a dialect.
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

/// Keep JSON failures distinct from validation of the decoded native fields.
pub fn parse_message(body: &PackageBody) -> Result<EventMeshMessage> {
    let PackageBody::Text(text) = body else {
        return Err(Error::InvalidMessage(
            "expected a UTF-8 JSON body for a TCP EventMesh message".into(),
        ));
    };
    EventMeshMessage::try_from(serde_json::from_str::<TcpWireMessage>(text)?)
}

// ---------------------------------------------------------------------------
// CloudEvents wire support
// ---------------------------------------------------------------------------

/// The frame encoder writes CloudEvent JSON bytes verbatim.
pub fn is_cloudevents(pkg: &Package) -> bool {
    pkg.header.get_string_property(ProtocolKey::PROTOCOL_TYPE) == Some(CLOUD_EVENTS_PROTOCOL)
}

/// Wrap a native [`cloudevents::Event`] into a [`Package`] with the given
/// command, using the CloudEvents JSON wire format
/// (`application/cloudevents+json`).
///
/// Sets `protocoltype=cloudevents`, `protocolversion=<event.specversion>`,
/// `protocoldesc=tcp` so the Java runtime's codec writes the body bytes
/// verbatim instead of re-serializing via Jackson.
///
/// # `datacontenttype` requirement
///
/// The CloudEvent's `datacontenttype` **must** be set to
/// `application/cloudevents+json`. The Java runtime's
/// `CloudEventsProtocolAdaptor.fromCloudEvent` (downlink path) uses
/// `datacontenttype` to resolve the CloudEvents `EventFormat` serializer
/// via `EventFormatProvider.resolveFormat(dataContentType)`. The only
/// registered format is `application/cloudevents+json`; any other value
/// (e.g. `application/json`, `text/plain`) causes `resolveFormat()` to
/// return null, so runtime delivery fails before the TCP consumer receives the
/// message. The Java TCP SDK also makes the same lookup on the upload path and
/// fails before sending when given another value.
///
/// This is a known EventMesh TCP compatibility constraint. Java examples meet
/// it by explicitly setting `datacontenttype = application/cloudevents+json`;
/// the Java SDK does not rewrite the value automatically.
///
/// This mirrors Java's `MessageUtils.buildPackage(cloudEvent, command)`:
/// the CloudEvent is serialized to JSON by the cloudevents crate's serde
/// impl (equivalent to `EventFormat.serialize` in Java), and the resulting
/// bytes are stored as [`PackageBody::Bytes`]. The TCP codec detects the
/// `cloudevents` protocol type and writes the raw bytes without further
/// JSON encoding.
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

    // Serialize the CloudEvent as CloudEvents JSON
    // (application/cloudevents+json). The cloudevents crate's serde impl
    // produces the canonical CloudEvents JSON format, matching what the Java
    // runtime's `EventFormatProvider.resolveFormat(JsonFormat.CONTENT_TYPE)`
    // expects on decode.
    // Java TCP callers set msgtype (e.g. "persistent") on the event itself.
    // Reply metadata has already been restored from the current request.
    let mut outbound = crate::transport::metadata::outbound_cloud_event(event, |key| {
        cmd == Command::ResponseToServer || key == MSG_TYPE
    })?;
    // Java SessionSender uses Long.parseLong((String) ttl) only for requests.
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
    // JsonCloudEventData.toBytes() renders a compact JSON document, including
    // quotes around a JSON string. Measure after normalizing text/byte input.
    if let (Some(limit), Some(cloudevents::Data::Json(data))) = (max_event_size, outbound.data()) {
        check_content_size(&serde_json::to_string(data)?, limit)?;
    }
    let json = serde_json::to_vec(&outbound)?;
    pkg.body = PackageBody::Bytes(json);

    Ok(pkg)
}

#[cfg(all(test, feature = "cloud_events"))]
pub(crate) fn build_cloud_event_package(
    event: &cloudevents::Event,
    cmd: Command,
) -> Result<Package> {
    encode_cloud_event(event.clone(), cmd, None)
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
    // Runtime reads data and indexes the session's send topics by subject
    // before routing even a RESPONSE_TO_SERVER to its reply topic.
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

/// Parse a CloudEvents body ([`PackageBody::Text`] or [`PackageBody::Bytes`])
/// back into a native [`cloudevents::Event`].
///
/// On the wire, CloudEvents bodies arrive as a JSON string in `Text` (the
/// codec decodes valid UTF-8 bodies as strings). This function reverses the
/// serialization done by [`encode_cloud_event`].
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
mod tests {
    use super::*;

    #[test]
    fn native_blank_ids_are_absent_from_body_and_header() {
        for (sequence, unique_id) in [("", " \t"), (" order-1 ", ""), (" ", "u1")] {
            let message: Message = EventMeshMessage::new("orders", "payload")
                .unwrap()
                .with_biz_seq_no(sequence)
                .with_unique_id(unique_id)
                .with_ttl_millis(500)
                .into();
            for cmd in [Command::AsyncMessageToServer, Command::ResponseToServer] {
                let frame = encode_outbound(message.clone(), cmd, None).unwrap();
                let PackageBody::Text(json) = frame.body else {
                    panic!("expected native TCP body");
                };
                let body: TcpWireMessage = serde_json::from_str(&json).unwrap();
                for (key, value) in [
                    ("seqnum", sequence),
                    ("uniqueid", unique_id),
                    ("ttl", "500"),
                ] {
                    let expected = (!value.trim().is_empty()).then_some(value);
                    assert_eq!(frame.header.get_string_property(key), expected);
                    assert_eq!(body.properties.get(key).map(String::as_str), expected);
                }
            }
        }
    }

    #[test]
    fn native_send_preserves_whitespace_and_long_ttl() {
        let ttl = i64::from(i32::MAX) + 1;
        let message: Message = EventMeshMessage::new("orders", " \t\n")
            .unwrap()
            .with_ttl_millis(ttl)
            .into();
        for cmd in [
            Command::AsyncMessageToServer,
            Command::BroadcastMessageToServer,
            Command::RequestToServer,
        ] {
            let package = encode_outbound(message.clone(), cmd, Some(3)).unwrap();
            let decoded = decode_message(&package).unwrap().into_event_mesh().unwrap();
            assert_eq!(decoded.content(), " \t\n");
            assert_eq!(decoded.ttl_millis(), Some(ttl));
        }
    }

    #[test]
    fn native_content_limit_counts_utf16_units_only() {
        let message: Message = EventMeshMessage::new("orders", "小🦀").unwrap().into();
        let cmd = Command::ResponseToServer;
        encode_outbound(message.clone(), cmd, Some(3)).unwrap();
        assert!(matches!(
            encode_outbound(message, cmd, Some(2)),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn native_delivery_hides_credentials_in_the_body_and_frame_headers() {
        let mut frame = package(Command::RequestToClient);
        frame
            .header
            .set_property(ProtocolKey::PROTOCOL_TYPE, EM_MESSAGE_PROTOCOL);
        frame.header.set_property("passwd", "frame-secret");
        frame.header.set_property("token", "frame-secret");
        frame.body = PackageBody::Text(
            serde_json::json!({
                "topic": "orders", "body": "request",
                "properties": {"passwd": "body-secret"},
                "headers": {"token": "body-secret"}
            })
            .to_string(),
        );
        let message = decode_message(&frame).unwrap().into_event_mesh().unwrap();
        for key in ["passwd", "token"] {
            assert_eq!(message.get_prop(key), None);
            assert_eq!(message.delivery_context().unwrap().attribute(key), None);
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_limit_counts_normalized_json_data_without_the_envelope() {
        use cloudevents::{Data, EventBuilder, EventBuilderV10};

        // Java counts the JSON string quotes, but ignores formatting whitespace.
        for data in [
            Data::Json(serde_json::json!("🦀")),
            Data::String("  \"🦀\"  ".into()),
            Data::Binary("  \"🦀\"  ".as_bytes().to_vec()),
        ] {
            let message: Message = EventBuilderV10::new()
                .id("1")
                .source("urn:test")
                .ty("test")
                .subject("orders")
                .data(REQUIRED_CE_DATA_CONTENT_TYPE, data)
                .build()
                .unwrap()
                .into();
            for cmd in [Command::AsyncMessageToServer, Command::ResponseToServer] {
                encode_outbound(message.clone(), cmd, Some(4)).unwrap();
                assert!(matches!(
                    encode_outbound(message.clone(), cmd, Some(3)),
                    Err(Error::InvalidArgument(_))
                ));
            }
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn incoming_cloud_events_hide_sender_credentials() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("1")
            .source("urn:test")
            .ty("test")
            .subject("orders")
            .extension("token", "sender")
            .extension("passwd", "sender")
            .extension("orderid", "123")
            .build()
            .unwrap();
        let wire = PackageBody::Bytes(serde_json::to_vec(&event).unwrap());
        let received = parse_cloud_event(&wire).unwrap();
        assert!(received.extension("token").is_none());
        assert!(received.extension("passwd").is_none());
        assert_eq!(received.extension("orderid"), event.extension("orderid"));
    }

    #[test]
    fn pending_delivery_uses_the_dialect_routing_field_only() {
        let mut frame = package(Command::AsyncMessageToClient);
        frame
            .header
            .set_property(ProtocolKey::PROTOCOL_TYPE, EM_MESSAGE_PROTOCOL);
        let wire = r#"{"topic":"orders","subject":"other","body":"payload"}"#;
        frame.body = PackageBody::Text(wire.into());
        assert_eq!(delivery_topic(&frame).as_deref(), Some("orders"));
        frame
            .header
            .set_property(ProtocolKey::PROTOCOL_TYPE, CLOUD_EVENTS_PROTOCOL);
        frame.body = PackageBody::Bytes(wire.as_bytes().to_vec());
        assert_eq!(delivery_topic(&frame).as_deref(), Some("other"));
        frame.body = PackageBody::Text("{".into());
        assert_eq!(delivery_topic(&frame), None);
    }

    #[test]
    fn native_tcp_sequence_prefers_seqnum_without_changing_the_frame_sequence() {
        for (seq, expected) in [("tcp", "tcp"), (" ", "http")] {
            let body = PackageBody::Text(serde_json::json!({
                "topic":"orders", "body":"payload", "properties":{"seqnum":seq,"bizseqno":"http"}
            }).to_string());
            let message = parse_message(&body).unwrap();
            assert_eq!(message.biz_seq_no(), Some(expected));
            assert!(message.properties().is_empty());
            let frame = build_message_package(message, Command::AsyncMessageToServer).unwrap();
            assert_eq!(frame.header.get_string_property("seqnum"), Some(expected));
            assert_ne!(frame.header.seq.as_deref(), Some(expected));
        }
    }

    #[test]
    fn native_tcp_msgtype_must_be_explicit_on_a_new_send() {
        let original = EventMeshMessage::new("orders", "payload")
            .unwrap()
            .with_property("msgtype", "persistent")
            .unwrap()
            .with_property("msg99type", "custom")
            .unwrap();
        let sent = build_message_package(original, Command::RequestToServer).unwrap();
        let mut received = parse_message(&sent.body).unwrap();
        assert_eq!(
            received.delivery_context().unwrap().attribute("msgtype"),
            Some("persistent")
        );
        assert_eq!(received.get_prop("msgtype"), None);
        let sent_type = |message: &EventMeshMessage, command| {
            let package = build_message_package(message.clone(), command).unwrap();
            let sent = parse_message(&package.body).unwrap();
            assert_eq!(sent.get_prop("msg99type"), Some("custom"));
            sent.delivery_context()
                .unwrap()
                .attribute(MSG_TYPE)
                .map(str::to_owned)
        };
        assert_eq!(sent_type(&received, Command::AsyncMessageToServer), None);
        received.set_prop("msgtype", "other").unwrap();
        assert_eq!(
            sent_type(&received, Command::BroadcastMessageToServer).as_deref(),
            Some("other")
        );
        assert_eq!(
            sent_type(&received, Command::ResponseToServer).as_deref(),
            Some("persistent")
        );
    }

    #[test]
    fn new_sequences_are_unique_cloud_event_ids() {
        let first = package(Command::RequestToServer).header.seq.unwrap();
        let second = package(Command::RequestToServer).header.seq.unwrap();
        assert_ne!(first, second);
        assert!(uuid::Uuid::parse_str(&first).is_ok());
    }

    #[test]
    fn delivery_ack_preserves_the_exact_sequence() {
        for seq in [Some("000123".to_owned()), None] {
            let ack = delivery_ack(Command::AsyncMessageToClientAck, seq.clone());
            assert_eq!(ack.header.seq, seq);
            assert_eq!(ack.header.cmd, Command::AsyncMessageToClientAck);
            assert_eq!(ack.header.code, 0);
            assert_eq!(ack.header.desc, None);
            assert!(ack.header.properties.is_empty());
            assert!(matches!(ack.body, PackageBody::Empty));
        }
    }

    #[test]
    fn native_property_names_are_validated_only_when_encoding() {
        let body = PackageBody::Text(
            r#"{"topic":"orders","body":"value","properties":{"invalid-key":"value"}}"#.into(),
        );
        let message = parse_message(&body).unwrap();
        assert_eq!(message.get_prop("invalid-key"), Some("value"));
        for command in [Command::AsyncMessageToServer, Command::ResponseToServer] {
            assert!(matches!(
                build_message_package(message.clone(), command),
                Err(Error::InvalidMessage(reason)) if reason.contains("invalid-key")
            ));
        }
    }

    #[test]
    fn build_message_sets_protocol_type() {
        let msg = EventMeshMessage::new("test", "hello").unwrap();
        let pkg = build_message_package(msg, Command::AsyncMessageToServer).expect("build pkg");
        assert_eq!(
            pkg.header.get_string_property(ProtocolKey::PROTOCOL_TYPE),
            Some(EM_MESSAGE_PROTOCOL)
        );
        assert_eq!(pkg.header.cmd, Command::AsyncMessageToServer);
    }

    #[test]
    fn publish_ack_without_a_verifiable_event_id_uses_header_correlation() {
        let mut ack = package(Command::AsyncMessageToServerAck);
        PublishIdentity::Native.check_ack(&ack).unwrap();
        for body in [
            "OK",
            r#"["other"]"#,
            r#"{"data":{"id":"other"}}"#,
            r#"{"id":null}"#,
            r#"{"id":123}"#,
            r#"{"id":"  "}"#,
        ] {
            ack.body = PackageBody::Text(body.into());
            PublishIdentity::Native.check_ack(&ack).unwrap();
        }
    }

    #[test]
    fn response_reads_header_code_and_desc() {
        // Server encodes ACK status in header.code/desc, not in properties.
        let mut pkg = package(Command::AsyncMessageToServerAck);
        pkg.header.code = 3; // TPS_OVERLOAD
        pkg.header.desc = Some("tps overload".into());
        // An irrelevant property that must NOT be read as the status.
        pkg.header.set_property("statuscode", "0");

        let resp = response_from_pkg(&pkg);
        assert_eq!(resp.code, Some(3));
        assert!(!resp.is_success());
        assert_eq!(resp.message.as_deref(), Some("tps overload"));
    }

    #[test]
    fn response_success_when_code_zero() {
        let mut pkg = package(Command::AsyncMessageToServerAck);
        pkg.header.code = 0;
        assert!(response_from_pkg(&pkg).is_success());
    }

    #[test]
    fn build_message_uses_tcp_wire_field_names() {
        // The Java runtime's TCP protocol deserializes the body into
        // `org.apache.eventmesh.common.protocol.tcp.EventMeshMessage`, which
        // uses `body` and `properties` — NOT `content` and `props`. If the SDK
        // emits the wrong field names, the server reads null for the content.
        let msg = EventMeshMessage::new("test-topic", "hello-body")
            .unwrap()
            .with_ttl_millis(4000);
        let pkg = build_message_package(msg, Command::AsyncMessageToServer).expect("build pkg");
        let json = match &pkg.body {
            PackageBody::Text(s) => s.as_str(),
            other => panic!("expected Text body, got {other:?}"),
        };
        assert!(
            json.contains("\"body\":\"hello-body\""),
            "body must use Java wire field 'body', got: {json}"
        );
        assert!(
            json.contains("\"properties\":"),
            "body must use Java wire field 'properties', got: {json}"
        );
        assert!(
            !json.contains("\"content\""),
            "must NOT emit SDK field 'content' on the wire, got: {json}"
        );
        assert!(
            !json.contains("\"props\""),
            "must NOT emit SDK field 'props' on the wire, got: {json}"
        );
    }

    #[test]
    fn parse_message_reads_tcp_wire_field_names() {
        // Simulate a JSON body produced by the Java server (uses body/properties).
        let server_json = r#"{"topic":"t","properties":{"k":"v"},"body":"payload"}"#;
        let msg = parse_message(&PackageBody::Text(server_json.into())).expect("parse");
        assert_eq!(msg.topic(), "t");
        assert_eq!(msg.content(), "payload");
        assert_eq!(msg.get_prop("k"), Some("v"));
    }

    #[test]
    fn parse_message_preserves_cross_transport_empty_body_and_ttl() {
        let server_json = r#"{"topic":"t","properties":{"ttl":"2147483648"},"body":""}"#;
        let message = parse_message(&PackageBody::Text(server_json.into())).expect("parse");
        assert_eq!(message.content(), "");
        assert_eq!(message.get_prop("ttl"), None);
        assert_eq!(message.ttl_millis(), Some(2_147_483_648));
    }

    #[test]
    fn parse_message_preserves_wire_headers() {
        // The Java runtime puts protocol-level metadata (e.g.
        // datacontenttype) in the wire `headers` field. These must not be
        // silently discarded when deserializing into EventMeshMessage.
        let server_json = r#"{"topic":"t","headers":{"datacontenttype":"application/json"},"properties":{"k":"v"},"body":"payload"}"#;
        let msg = parse_message(&PackageBody::Text(server_json.into())).expect("parse");
        assert_eq!(msg.content(), "payload");
        assert_eq!(msg.get_prop("k"), Some("v"));
        assert_eq!(
            msg.data_content_type(),
            Some("application/json"),
            "wire content type must populate its dedicated field"
        );
    }

    #[test]
    fn wire_format_round_trip() {
        let original = EventMeshMessage::new("round-trip", "payload")
            .unwrap()
            .with_property("key", "val")
            .unwrap();
        let pkg = build_message_package(original.clone(), Command::AsyncMessageToServer)
            .expect("build pkg");
        let parsed = parse_message(&pkg.body).expect("parse");
        assert_eq!(parsed.topic, original.topic);
        assert_eq!(parsed.content, original.content);
        assert_eq!(parsed.props, original.props);
    }

    #[test]
    fn is_cloudevents_detects_protocol() {
        let em_pkg = package(Command::AsyncMessageToServer);
        assert!(!is_cloudevents(&em_pkg));

        let mut ce_pkg = package(Command::AsyncMessageToServer);
        ce_pkg
            .header
            .set_property(ProtocolKey::PROTOCOL_TYPE, CLOUD_EVENTS_PROTOCOL);
        assert!(is_cloudevents(&ce_pkg));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloudevents_build_sets_protocol_headers() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("ce-1")
            .source("https://example.com")
            .ty("com.example.test")
            .subject("ce-topic")
            .data(
                "application/cloudevents+json",
                serde_json::json!({"hello": "world"}),
            )
            .build()
            .expect("valid event");

        let pkg =
            build_cloud_event_package(&event, Command::AsyncMessageToServer).expect("build pkg");
        assert_eq!(
            pkg.header.get_string_property(ProtocolKey::PROTOCOL_TYPE),
            Some(CLOUD_EVENTS_PROTOCOL)
        );
        assert_eq!(
            pkg.header.get_string_property(ProtocolKey::PROTOCOL_DESC),
            Some(PROTOCOL_DESC_TCP)
        );
        assert_eq!(
            pkg.header
                .get_string_property(ProtocolKey::PROTOCOL_VERSION),
            Some("1.0")
        );
        assert_eq!(pkg.header.cmd, Command::AsyncMessageToServer);
        // Body must be Bytes (raw JSON, not re-encoded).
        assert!(matches!(pkg.body, PackageBody::Bytes(_)));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_encoding_rejects_missing_runtime_fields_and_invalid_extensions() {
        use cloudevents::{AttributesWriter, EventBuilder, EventBuilderV10};

        let mut event = EventBuilderV10::new()
            .id("reply")
            .source("urn:reply")
            .ty("reply")
            .data(REQUIRED_CE_DATA_CONTENT_TYPE, serde_json::json!("reply"))
            .build()
            .unwrap();
        let check = |event: &cloudevents::Event, field: &str| {
            for command in [Command::BroadcastMessageToServer, Command::ResponseToServer] {
                assert!(matches!(
                    build_cloud_event_package(event, command),
                    Err(Error::InvalidMessage(message)) if message.contains(field)
                ));
            }
        };
        check(&event, "subject");
        event.set_subject(Some(" "));
        check(&event, "subject");
        event.set_subject(Some("orders"));
        event.set_extension("invalid-key", "value");
        check(&event, "invalid-key");
        event.remove_extension("invalid-key");
        event.take_data();
        event.set_datacontenttype(Some(REQUIRED_CE_DATA_CONTENT_TYPE));
        check(&event, "data is required");
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn only_cloud_event_requests_encode_integer_ttl_as_text() {
        use cloudevents::{event::ExtensionValue, EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("request")
            .source("urn:test")
            .ty("order")
            .subject("orders")
            .data(REQUIRED_CE_DATA_CONTENT_TYPE, serde_json::json!("payload"))
            .extension("ttl", 4000_i64)
            .extension("attempt", 2_i64)
            .build()
            .unwrap();

        for (command, ttl) in [
            (Command::RequestToServer, ExtensionValue::from("4000")),
            (Command::AsyncMessageToServer, ExtensionValue::Integer(4000)),
            (
                Command::BroadcastMessageToServer,
                ExtensionValue::Integer(4000),
            ),
            (Command::ResponseToServer, ExtensionValue::Integer(4000)),
        ] {
            let package = build_cloud_event_package(&event, command).unwrap();
            let decoded = parse_cloud_event(&package.body).unwrap();
            assert_eq!(decoded.extension("ttl"), Some(&ttl));
            assert_eq!(
                decoded.extension("attempt"),
                Some(&ExtensionValue::Integer(2))
            );
        }
        assert_eq!(event.extension("ttl"), Some(&ExtensionValue::Integer(4000)));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloud_event_request_rejects_unparseable_ttl_locally() {
        use cloudevents::{event::ExtensionValue, EventBuilder, EventBuilderV10};

        let mut event = EventBuilderV10::new()
            .id("request")
            .source("urn:test")
            .ty("order")
            .subject("orders")
            .data(REQUIRED_CE_DATA_CONTENT_TYPE, serde_json::json!("payload"))
            .build()
            .unwrap();

        for ttl in [
            ExtensionValue::Boolean(true),
            ExtensionValue::from("4000ms"),
            ExtensionValue::from("9223372036854775808"),
        ] {
            event.set_extension("ttl", ttl);
            assert!(matches!(
                build_cloud_event_package(&event, Command::RequestToServer),
                Err(Error::InvalidMessage(message)) if message.contains("ttl")
            ));
        }
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn cloudevents_round_trip() {
        use cloudevents::{AttributesReader, EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("ce-rt-1")
            .source("https://example.com")
            .ty("com.example.test")
            .subject("ce-round-trip")
            .data(
                REQUIRED_CE_DATA_CONTENT_TYPE,
                serde_json::json!("hello cloudevents"),
            )
            .build()
            .expect("valid event");

        let pkg =
            build_cloud_event_package(&event, Command::AsyncMessageToServer).expect("build pkg");
        assert!(is_cloudevents(&pkg));

        // Parse back — the codec would deliver the body as Text (valid UTF-8).
        let body_text = match &pkg.body {
            PackageBody::Bytes(b) => {
                PackageBody::Text(String::from_utf8(b.clone()).expect("cloudevents json is utf-8"))
            }
            ref other => panic!("expected Bytes body, got {other:?}"),
        };
        let parsed = parse_cloud_event(&body_text).expect("parse cloudevent");
        assert_eq!(parsed.subject(), Some("ce-round-trip"));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn shared_cloudevent_builder_rejects_incompatible_content_type() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("ce-invalid")
            .source("https://example.com")
            .ty("com.example.test")
            .data("application/json", serde_json::json!({"hello": "world"}))
            .build()
            .unwrap();

        assert!(matches!(
            build_cloud_event_package(&event, Command::ResponseToServer),
            Err(Error::InvalidMessage(message))
                if message.contains(REQUIRED_CE_DATA_CONTENT_TYPE)
        ));
    }

    #[cfg(feature = "cloud_events")]
    #[test]
    fn shared_cloudevent_builder_rejects_missing_content_type() {
        use cloudevents::{EventBuilder, EventBuilderV10};

        let event = EventBuilderV10::new()
            .id("ce-invalid")
            .source("https://example.com")
            .ty("com.example.test")
            .build()
            .unwrap();

        assert!(matches!(
            build_cloud_event_package(&event, Command::ResponseToServer),
            Err(Error::InvalidMessage(_))
        ));
    }
}
