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
use eventmesh::Error;
use http::{HeaderMap, HeaderValue};

fn push(content: &str, protocol: Option<&str>) -> PushMessageRequestBody {
    let extfields = protocol
        .map(|protocol| serde_json::json!({"protocoltype": protocol}).to_string())
        .unwrap_or_default();
    let body = serde_urlencoded::to_string([
        ("topic", "orders"),
        ("content", content),
        ("extFields", &extfields),
    ])
    .unwrap();
    parse_push_body(&body).unwrap()
}

fn delivered_order() -> EventMeshMessage {
    let form = serde_urlencoded::to_string([
        ("topic", "orders"),
        ("content", "created"),
        ("bizseqno", "s"),
        ("uniqueId", "u"),
        (
            "extFields",
            r#"{"ttl":"7000","queueid":"3","region":"west"}"#,
        ),
    ])
    .unwrap();
    parse_push_body(&form)
        .unwrap()
        .to_message(&HeaderMap::new())
        .unwrap()
        .into_event_mesh()
        .unwrap()
}

#[test]
fn retarget_discards_wire_metadata_and_preserves_business_fields() {
    let original = delivered_order();
    assert!(original.delivery_context().is_some());
    let forwarded = original.retarget("orders.v2").unwrap();
    assert_eq!(forwarded.topic(), "orders.v2");
    assert_eq!(forwarded.content(), "created");
    assert_eq!(forwarded.biz_seq_no(), Some("s"));
    assert_eq!(forwarded.unique_id(), Some("u"));
    assert_eq!(forwarded.ttl_millis(), Some(7000));
    assert_eq!(forwarded.get_prop("region"), Some("west"));
    assert_eq!(forwarded.get_prop("queueid"), None);
    assert!(forwarded.delivery_context().is_none());
}

#[test]
fn remove_prop_edits_only_business_properties() {
    let original = delivered_order();
    assert_eq!(
        original.delivery_context().unwrap().attribute("queueid"),
        Some("3")
    );
    let mut message = original.clone().with_property("tenant", "west").unwrap();
    assert_eq!(message.remove_prop("tenant").as_deref(), Some("west"));
    assert_eq!(message.remove_prop("tenant"), None);
    assert_eq!(message.remove_prop("ttl"), None);
    assert_eq!(message.remove_prop("queueid"), None);
    assert_eq!(message, original);
}

#[test]
fn rejects_unknown_protocol_in_headers_or_extensions() {
    let mut headers = HeaderMap::new();
    headers.insert("protocoltype", "openmessage".parse().unwrap());
    for (body, headers) in [
        (push("created", None), headers),
        (push("created", Some("openmessage")), HeaderMap::new()),
    ] {
        assert!(matches!(
            body.to_message(&headers),
            Err(Error::Protocol {
                transport: "http",
                ..
            })
        ));
    }
}

#[test]
fn rejects_conflicting_protocol_sources() {
    let mut headers = HeaderMap::new();
    headers.insert("protocoltype", "eventmeshmessage".parse().unwrap());
    assert!(matches!(
        push("created", Some("cloudevents")).to_message(&headers),
        Err(Error::Protocol {
            transport: "http",
            ..
        })
    ));
}

#[test]
fn rejects_malformed_protocol_metadata() {
    let mut headers = HeaderMap::new();
    headers.insert("protocoltype", HeaderValue::from_bytes(&[0xff]).unwrap());
    assert!(matches!(
        push("created", None).to_message(&headers),
        Err(Error::Protocol {
            transport: "http",
            ..
        })
    ));

    let mut body = push("created", None);
    body.extfields = Some("invalid JSON".into());
    assert!(matches!(
        body.to_message(&HeaderMap::new()),
        Err(Error::Protocol {
            transport: "http",
            ..
        })
    ));
}

#[cfg(feature = "cloud_events")]
#[test]
fn preserves_cloud_events_from_either_or_both_protocol_sources() {
    use cloudevents::{EventBuilder, EventBuilderV10};

    let event = EventBuilderV10::new()
        .id("event-1")
        .source("urn:test")
        .ty("orders.created")
        .subject("orders")
        .data(
            "application/json",
            serde_json::json!({"text": "订单 + & ="}),
        )
        .extension("custom", "value")
        .build()
        .unwrap();
    let content = serde_json::to_string(&event).unwrap();
    for (header, extension) in [(true, false), (false, true), (true, true)] {
        let mut headers = HeaderMap::new();
        if header {
            headers.insert("protocoltype", "cloudevents".parse().unwrap());
        }
        let body = push(&content, extension.then_some("cloudevents"));
        assert_eq!(
            body.to_message(&headers).unwrap(),
            Message::CloudEvent(event.clone())
        );
    }
}

#[cfg(feature = "cloud_events")]
#[test]
fn rejects_grpc_webhook_data_even_if_it_looks_like_a_cloud_event() {
    let nested_event = serde_json::json!({
        "specversion": "1.0", "id": "inner", "source": "urn:orders", "type": "order.created"
    })
    .to_string();
    let mut headers = HeaderMap::new();
    headers.insert("protocoltype", "cloudevents".parse().unwrap());
    headers.insert("protocoldesc", "grpc-cloud-event".parse().unwrap());
    let mut body = push(&nested_event, None);
    assert!(matches!(
        body.to_message(&headers),
        Err(Error::Unsupported(_))
    ));

    body.extfields = Some(
        serde_json::json!({"protocoltype": "cloudevents", "protocoldesc": "grpc-cloud-event"})
            .to_string(),
    );
    assert!(matches!(
        body.to_message(&HeaderMap::new()),
        Err(Error::Unsupported(_))
    ));
}

#[cfg(feature = "cloud_events")]
#[test]
fn rejects_malformed_cloud_event_payload() {
    assert!(matches!(
        push("invalid JSON", Some("cloudevents")).to_message(&HeaderMap::new()),
        Err(Error::Codec(_))
    ));
}

#[cfg(not(feature = "cloud_events"))]
#[test]
fn rejects_cloud_events_when_feature_is_disabled() {
    let mut headers = HeaderMap::new();
    headers.insert("protocoltype", "cloudevents".parse().unwrap());
    for (body, headers) in [
        (push("{}", None), headers),
        (push("{}", Some("cloudevents")), HeaderMap::new()),
    ] {
        assert!(matches!(
            body.to_message(&headers),
            Err(Error::Unsupported(_))
        ));
    }
}
