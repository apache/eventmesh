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

use super::*;

#[cfg(feature = "cloud_events")]
pub(crate) fn build_cloud_event_package(
    event: &cloudevents::Event,
    cmd: Command,
) -> Result<Package> {
    encode_cloud_event(event.clone(), cmd, None)
}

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
        let body = PackageBody::Text(
            serde_json::json!({
                "topic":"orders", "body":"payload", "properties":{"seqnum":seq,"bizseqno":"http"}
            })
            .to_string(),
        );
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
    let pkg =
        build_message_package(original.clone(), Command::AsyncMessageToServer).expect("build pkg");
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

    let pkg = build_cloud_event_package(&event, Command::AsyncMessageToServer).expect("build pkg");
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

    let pkg = build_cloud_event_package(&event, Command::AsyncMessageToServer).expect("build pkg");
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
