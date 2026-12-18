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

#[test]
fn into_content_reuses_the_payload_buffer() {
    let message = EventMeshMessage::new("orders", "订单已创建 📦").unwrap();
    let buffer = message.content().as_ptr();
    let content = message.into_content();
    assert_eq!(content, "订单已创建 📦");
    assert_eq!(content.as_ptr(), buffer);
}

#[test]
fn forwarding_moves_business_fields_and_drops_the_delivery_context() {
    let mut message = EventMeshMessage::new("orders", "created")
        .unwrap()
        .with_biz_seq_no("seq")
        .with_unique_id("id")
        .with_property("tenant", "west")
        .unwrap()
        .with_ttl_millis(5000)
        .with_data_content_type("text/plain");
    let mut expected = message.clone();
    expected.topic = "orders.v2".into();
    message.delivery_context = Some(Box::default());
    let payload = message.content().as_ptr();
    let forwarded = message.retarget("orders.v2").unwrap();
    assert_eq!(forwarded, expected);
    assert_eq!(forwarded.content().as_ptr(), payload);
    assert!(forwarded.retarget(" ").is_err());
}

#[test]
fn retaining_properties_only_filters_extensions() {
    let mut message = EventMeshMessage::new("orders", "created")
        .unwrap()
        .with_unique_id("id")
        .with_ttl_millis(5000)
        .with_property("tenant", "west")
        .unwrap();
    message.delivery_context = Some(Box::default());
    let expected = message.clone();
    message.set_prop("local", "west").unwrap();
    message.set_prop("region", "internal").unwrap();

    message.retain_properties(|key, value| key != "local" && value != "internal");
    assert_eq!(message, expected);
}

#[test]
fn consuming_methods_set_business_fields() {
    let m = EventMeshMessage::new("t", "c")
        .unwrap()
        .with_biz_seq_no("b")
        .with_unique_id("u")
        .with_property("k", "v")
        .unwrap()
        .with_ttl_millis(1000);
    assert_eq!(m.topic(), "t");
    assert_eq!(m.content(), "c");
    assert_eq!(m.unique_id(), Some("u"));
    assert_eq!(m.biz_seq_no(), Some("b"));
    assert_eq!(m.get_prop("k"), Some("v"));
    assert_eq!(m.ttl_millis(), Some(1000));
}

#[test]
fn construction_requires_a_nonblank_topic_but_preserves_empty_content() {
    assert!(EventMeshMessage::new(" ", "content").is_err());
    assert_eq!(EventMeshMessage::new("topic", "").unwrap().content(), "");
    assert_eq!(
        EventMeshMessage::new("topic", "\t").unwrap().content(),
        "\t"
    );
}

#[test]
fn business_properties_reject_reserved_metadata() {
    for key in [
        "ttl",
        "timeout",
        "queueoffset",
        "protocoldesc",
        "sys",
        "passwd",
        "seqnum",
        "datacontenttype",
        "cluster",
        "req0sys",
        "correlation99id",
        "reply99to99client",
    ] {
        let mut message = EventMeshMessage::new("t", "c").unwrap();
        assert!(message.set_prop(key, "value").is_err());
        assert!(message.properties().is_empty());
        assert!(message.delivery_context().is_none());
        assert!(message.with_property(key, "value").is_err());
    }
    let mut message = EventMeshMessage::new("t", "c")
        .unwrap()
        .with_data_content_type("application/json")
        .with_property("requestid", "business-id")
        .unwrap();
    message.set_prop("custom", "value").unwrap();
    assert_eq!(message.get_prop("requestid"), Some("business-id"));
    assert_eq!(message.data_content_type(), Some("application/json"));
}
