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
use crate::common::status_code::RequestCode;
use crate::config::{Credentials, Identity};

/// 将 `(key, value)` 列表按表单格式编码为 URL-encoded 请求体字符串。
fn form_encode(fields: &[(String, String)]) -> String {
    serde_urlencoded::to_string(fields).unwrap_or_default()
}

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
                let encoded =
                    wire.get("data_base64").is_some() || wire["datacontentencoding"] == "base64";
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
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
    let encoded = form_encode(&fields);
    assert!(encoded.contains("topic=test-topic"));
    assert!(encoded.contains("bizseqno=seq-1"));
    // content 应为原始消息内容字符串，而非把整条消息序列化成 JSON
    // （与 Java SDK 的 EventMeshMessageProducer 保持一致）。
    assert!(encoded.contains("content=hello"));
    assert!(!encoded.contains("biz_seq_no"));
}

#[test]
fn encode_publish_auto_generates_ids_when_missing() {
    let msg = EventMeshMessage::new("t", "c").unwrap();
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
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
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
    let map: HashMap<String, String> = fields.into_iter().collect();
    assert_eq!(map.get("bizseqno"), Some(&"my-seq".to_string()));
    assert_eq!(map.get("uniqueid"), Some(&"my-uid".to_string()));
}

#[test]
fn encode_publish_keeps_identity_out_of_body() {
    let msg = EventMeshMessage::new("t", "c").unwrap();
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
    let encoded = form_encode(&fields);
    // 身份信息必须放在 HTTP 请求头里，不能出现在请求体中。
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
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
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
        .unwrap()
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
    // 测试当 crate 内部状态被写入非法保留键时，编码器的兜底防护逻辑。
    msg.props.insert("ttl".into(), "99000".into());
    msg.props.insert("bizseqno".into(), "stale-seq".into());
    msg.props.insert("uniqueid".into(), "stale-uid".into());
    msg.props.insert("topic".into(), "stale-topic".into());
    msg.props.insert("content".into(), "stale-content".into());
    msg.props
        .insert("producergroup".into(), "stale-group".into());
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
    let map: HashMap<String, String> = fields.into_iter().collect();
    let ext = map.get("extFields").expect("extFields should be present");
    let props: HashMap<String, String> = serde_json::from_str(ext).unwrap();
    // 非保留键正常保留。
    assert_eq!(props.get("key1"), Some(&"val1".to_string()));
    // 保留键会被过滤掉——它们已经作为独立表单字段输出，不能再通过
    // extFields 反向覆盖。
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
    // 测试当 crate 内部状态被写入非法保留键时，编码器的兜底防护逻辑。
    msg.props.insert("ttl".into(), "99000".into());
    msg.props.insert("bizseqno".into(), "stale".into());
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
    // 所有属性都是保留键，因此根本不应输出 extFields 字段。
    assert!(!fields.iter().any(|(k, _)| k == "extFields"));
}

#[test]
fn encode_publish_omits_ext_fields_when_empty() {
    let msg = EventMeshMessage::new("t", "c").unwrap();
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
    assert!(!fields.iter().any(|(k, _)| k == "extFields"));
}

#[test]
fn encode_publish_defaults_ttl_when_unset() {
    // Runtime 的 SendSyncMessageProcessor 遇到空 TTL 会报
    // EVENTMESH_PROTOCOL_BODY_ERR，因此 encode_publish 必须始终输出 TTL。
    let msg = EventMeshMessage::new("t", "c").unwrap();
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
    let map: HashMap<String, String> = fields.into_iter().collect();
    let ttl = map.get("ttl").expect("ttl should always be present");
    assert_eq!(ttl, &DEFAULT_MESSAGE_TTL.to_string());
}

#[test]
fn encode_publish_keeps_caller_supplied_ttl() {
    let msg = EventMeshMessage::new("t", "c")
        .unwrap()
        .with_ttl_millis(30_000);
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
    let map: HashMap<String, String> = fields.into_iter().collect();
    assert_eq!(map.get("ttl"), Some(&"30000".to_string()));
}

#[test]
fn encode_publish_ignores_ttl_prop_when_field_unset() {
    // 普通扩展属性永远不会用来设置原生消息的 TTL。
    let mut msg = EventMeshMessage::new("t", "c").unwrap();
    // 测试当 crate 内部状态被写入非法保留键时，编码器的兜底防护逻辑。
    msg.props.insert(ProtocolKey::TTL.into(), "99000".into());
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
    let map: HashMap<String, String> = fields.into_iter().collect();
    assert_eq!(map.get("ttl"), Some(&DEFAULT_MESSAGE_TTL.to_string()));
}

#[test]
fn encode_publish_typed_ttl_takes_precedence_over_prop() {
    let mut msg = EventMeshMessage::new("t", "c")
        .unwrap()
        .with_ttl_millis(7_000);
    // 测试当 crate 内部状态被写入非法保留键时，编码器的兜底防护逻辑。
    msg.props.insert(ProtocolKey::TTL.into(), "99000".into());
    let fields = encode_publish(msg, "DefaultProducerGroup").unwrap();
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
    // Runtime 放在 `content` 里的是“业务载荷”，而不是序列化后的
    // EventMeshMessage。就算业务 JSON 碰巧带有 `create_time` 字段，也绝不能
    // 误判为完整的 EventMeshMessage，而必须原样保留内容并正确应用表单层的
    // 元数据（topic、bizseqno、extFields）。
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
    // Runtime 会以驼峰命名的 extFields 发送 JSON 编码后的键值映射字符串。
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
    // serde_urlencoded 会把空格编码为 '+'。
    assert!(encoded.contains("key=val+ue"));
}
