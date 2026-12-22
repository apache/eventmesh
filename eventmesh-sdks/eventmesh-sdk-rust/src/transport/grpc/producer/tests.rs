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
use crate::config::GrpcConfig;
use crate::EventMeshMessage;

#[test]
fn publish_validation_rejects_missing_topic_or_empty_content() {
    assert!(EventMeshMessage::new("", "body").is_err());
    assert!(validate_nonempty_publish(&EventMeshMessage::new("topic", "").unwrap()).is_err());
    assert!(validate_nonempty_publish(&EventMeshMessage::new("topic", " ").unwrap()).is_ok());
}

#[tokio::test]
async fn publishing_operations_reject_invalid_payloads_before_rpc() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = GrpcConfig::new(
        crate::config::Endpoint::new("127.0.0.1", listener.local_addr().unwrap().port()).unwrap(),
    )
    .with_request_timeout(Duration::from_millis(10));
    let producer = GrpcProducer::new(
        GrpcChannel::connect_lazy(config).unwrap(),
        "validation-test",
    )
    .unwrap();
    assert!(matches!(
        producer.publish_batch(std::iter::empty::<Message>()).await,
        Err(Error::InvalidArgument(_))
    ));
    #[cfg(feature = "cloud_events")]
    {
        use cloudevents::{EventBuilder, EventBuilderV10};
        let native = EventMeshMessage::new("orders", "created").unwrap();
        let event = EventBuilderV10::new()
            .id("order-1")
            .source("urn:orders")
            .ty("order.created")
            .subject("orders")
            .data("text/plain", "created")
            .build()
            .unwrap();
        let mixed = [Message::from(native), Message::from(event)];
        assert!(matches!(
            producer.publish_batch(mixed).await,
            Err(Error::Unsupported(_))
        ));
    }
    for message in [
        EventMeshMessage::new("orders", "").unwrap(),
        EventMeshMessage::new("orders", "payload")
            .unwrap()
            .with_ttl_millis(0),
    ] {
        assert!(matches!(
            producer.publish(message.clone()).await,
            Err(Error::InvalidMessage(_))
        ));
        assert!(matches!(
            producer.publish_batch([message.clone()]).await,
            Err(Error::InvalidMessage(_))
        ));
        assert!(matches!(
            producer
                .request_reply_with_timeout(message, Duration::from_millis(10))
                .await,
            Err(Error::InvalidMessage(_))
        ));
    }
    #[cfg(feature = "cloud_events")]
    for payload in [
        cloudevents::Data::String("pong".into()),
        cloudevents::Data::Binary(b"pong".to_vec()),
    ] {
        use cloudevents::{EventBuilder, EventBuilderV10};
        let event = EventBuilderV10::new()
            .id("wrong-content-type")
            .source("urn:orders")
            .ty("test")
            .subject("orders")
            .data("application/order+json", payload)
            .build()
            .unwrap();
        assert!(matches!(
            producer.publish(event.clone()).await,
            Err(Error::InvalidMessage(_))
        ));
        assert!(matches!(
            producer.publish_batch([event.clone()]).await,
            Err(Error::InvalidMessage(_))
        ));
        assert!(matches!(
            producer.request_reply(event).await,
            Err(Error::InvalidMessage(_))
        ));
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(10), listener.accept())
            .await
            .is_err(),
        "invalid operations must not initiate an RPC"
    );
}
