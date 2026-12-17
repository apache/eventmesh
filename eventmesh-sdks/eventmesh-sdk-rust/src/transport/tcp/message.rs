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
mod tests;

#[cfg(all(test, feature = "cloud_events"))]
pub(crate) use tests::build_cloud_event_package;
