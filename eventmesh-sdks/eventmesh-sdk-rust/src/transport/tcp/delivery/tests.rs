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
use cloudevents::{AttributesReader, Data, EventBuilder, EventBuilderV10};

#[test]
fn cloud_event_reply_inherits_only_a_missing_subject_from_either_request_kind() {
    let event = EventBuilderV10::new()
        .id("reply")
        .source("urn:test")
        .ty("response")
        .extension("msgtype", "foreign")
        .data(
            "application/cloudevents+json",
            serde_json::json!({"result": "ok"}),
        )
        .build()
        .unwrap();
    let request = EventBuilderV10::new()
        .id("request")
        .source("urn:test")
        .ty("request")
        .subject("orders")
        .data("application/cloudevents+json", "request")
        .build()
        .unwrap();
    for original in [
        Message::EventMesh(crate::EventMeshMessage::new("orders", "request").unwrap()),
        Message::CloudEvent(request),
    ] {
        let mut reply = Message::CloudEvent(event.clone());
        inherit_request_metadata(&mut reply, (&original).into()).unwrap();
        let wire = message::encode_outbound(reply, Command::ResponseToServer, None).unwrap();
        let decoded = message::parse_cloud_event(&wire.body).unwrap();
        assert_eq!(decoded.subject(), Some("orders"));
        assert_eq!(decoded.data(), event.data());
        assert!(decoded.extension("msgtype").is_none());
    }
}

#[test]
fn native_request_keeps_cloud_event_reply_data_and_replaces_foreign_route() {
    let request = message::parse_message(&super::super::frame::PackageBody::Text(
        serde_json::json!({
            "topic": "requests", "body": "request",
            "properties": {"ttl": "5000", "cluster": "current", "custom": "request",
                "seqnum": "request-seq", "msgtype": "persistent", "tenant": "alpha",
                "data": "original request property", "data_base64": "conflict"}
        })
        .to_string(),
    ))
    .unwrap();
    let event = EventBuilderV10::new()
        .id("reply-id")
        .source("urn:reply")
        .ty("reply")
        .subject("replies")
        .data("application/cloudevents+json", vec![0, 255, 128])
        .extension("cluster", "foreign")
        .extension("msgtype", "foreign")
        .extension("bizseqno", "reply-seq")
        .extension("req0group", "foreign-only")
        .extension("custom", "reply")
        .build()
        .unwrap();
    let mut reply = Message::CloudEvent(event.clone());

    inherit_request_metadata(&mut reply, (&Message::EventMesh(request)).into()).unwrap();
    let Message::CloudEvent(reply) = reply else {
        panic!("reply dialect changed")
    };
    assert_eq!(reply.data(), event.data());
    assert!(reply.extension("data").is_none());
    assert!(reply.extension("data_base64").is_none());
    assert!(reply.extension("tenant").is_none());
    assert!(matches!(reply.data(), Some(Data::Binary(bytes)) if bytes == &[0, 255, 128]));
    assert_eq!(reply.id(), event.id());
    assert_eq!(reply.source(), event.source());
    assert_eq!(reply.datacontenttype(), event.datacontenttype());
    assert_eq!(reply.extension("cluster").unwrap().to_string(), "current");
    assert_eq!(
        reply.extension("msgtype").unwrap().to_string(),
        "persistent"
    );
    assert_eq!(
        reply.extension("bizseqno").unwrap().to_string(),
        "reply-seq"
    );
    assert!(reply.extension("seqnum").is_none());
    assert!(reply.extension("req0group").is_none());
    assert_eq!(reply.extension("custom").unwrap().to_string(), "reply");
    assert_eq!(reply.extension("ttl").unwrap().to_string(), "5000");
}

#[test]
fn cloud_event_request_only_supplies_metadata_to_native_reply() {
    let request = EventBuilderV10::new()
        .id("request-id")
        .source("urn:request")
        .ty("request")
        // No subject or payload is needed to inherit routing metadata.
        .extension("cluster", "current")
        .extension("ttl", 5000)
        .extension("seqnum", "sequence")
        .extension("bizseqno", "conflicting-alias")
        .extension("msgtype", "persistent")
        .extension("tenant", "alpha")
        .extension("custom", "request")
        .build()
        .unwrap();
    let native = crate::EventMeshMessage::new("replies", "reply payload")
        .unwrap()
        .with_data_content_type("text/plain")
        .with_property("custom", "reply")
        .unwrap()
        .with_property("msgtype", "foreign")
        .unwrap();
    let mut reply = Message::EventMesh(native);

    inherit_request_metadata(&mut reply, (&Message::CloudEvent(request)).into()).unwrap();
    let wire = message::encode_outbound(reply, Command::ResponseToServer, None).unwrap();
    let reply = message::parse_message(&wire.body).unwrap();
    assert_eq!(
        reply.delivery_context().unwrap().attribute("msgtype"),
        Some("persistent")
    );
    assert_eq!(reply.content(), "reply payload");
    assert_eq!(reply.data_content_type(), Some("text/plain"));
    assert_eq!(reply.ttl_millis(), Some(5000));
    assert_eq!(reply.biz_seq_no(), Some("sequence"));
    assert_eq!(reply.get_prop("custom"), Some("reply"));
    assert_eq!(reply.get_prop("tenant"), None);
    assert_eq!(
        reply.delivery_context().unwrap().attribute("cluster"),
        Some("current")
    );
}
