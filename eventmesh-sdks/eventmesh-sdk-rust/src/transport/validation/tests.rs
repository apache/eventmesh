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
#[test]
fn source_accepts_relative_references_and_rejects_malformed_uris() {
    use cloudevents::{AttributesWriter, Event};

    let mut event = Event::default();
    for source in ["/", "/orders/配送", "urn:example:orders", "../a%20b"] {
        event.set_source(source);
        validate_cloud_event_source(&event).unwrap();
    }
    for source in ["bad uri", "/orders/%Q0", "http://[::1"] {
        event.set_source(source);
        assert!(matches!(
            validate_cloud_event_source(&event),
            Err(Error::InvalidMessage(_))
        ));
    }
}

#[test]
fn extension_validation_never_normalizes_a_business_key() {
    for key in ["requestid", "order1", "keys", "tag", "x99custom"] {
        validate_extension_name(key).unwrap();
    }
    for key in ["", "order_id", "orderId", "order-id", "订单"] {
        let message = EventMeshMessage::new("orders", "payload")
            .unwrap()
            .with_property(key, "value")
            .unwrap();
        let error = validate_extension_name(key).unwrap_err();
        assert!(matches!(error, Error::InvalidMessage(_)));
        assert!(error.to_string().contains(&format!("{key:?}")));
        assert_eq!(message.get_prop(key), Some("value"));
    }
}

#[cfg(any(feature = "grpc", feature = "tcp"))]
#[test]
fn grpc_and_tcp_accept_whitespace_but_require_a_payload() {
    let empty = EventMeshMessage::new("topic", "").unwrap();
    assert!(validate_native_publish(&empty).is_ok());
    assert!(validate_nonempty_publish(&empty).is_err());
    let whitespace = EventMeshMessage::new("topic", " \t ").unwrap();
    assert!(validate_nonempty_publish(&whitespace).is_ok());
}

#[test]
fn ttl_is_preserved_at_construction_and_validated_for_publish() {
    let message = EventMeshMessage::new("topic", "content")
        .unwrap()
        .with_ttl_millis(0);
    assert_eq!(message.ttl_millis(), Some(0));
    assert!(validate_native_publish(&message).is_err());
}

#[test]
fn publish_accepts_positive_ttl_beyond_i32() {
    let wide = EventMeshMessage::new("topic", "content")
        .unwrap()
        .with_ttl_millis(i64::from(i32::MAX) + 1);
    validate_native_publish(&wide).unwrap();

    let invalid = EventMeshMessage::new("topic", "content")
        .unwrap()
        .with_ttl_millis(-1);
    assert!(validate_native_publish(&invalid).is_err());
}
