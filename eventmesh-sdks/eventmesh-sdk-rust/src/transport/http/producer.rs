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

//! HTTP producer.

#[cfg(feature = "cloud_events")]
use cloudevents::AttributesReader;

use crate::common::status_code::RequestCode;
use crate::config::validate_group;
use crate::error::Result;
use crate::message::{Message, PublishReceipt};
use crate::model::EventMeshProtocolType;
use crate::transport::http::client::HttpClient;
use crate::transport::http::codec;

/// HTTP publishing capability created by [`HttpClient::producer`].
pub struct HttpProducer {
    client: HttpClient,
    group: String,
}

impl HttpProducer {
    pub(crate) fn new(client: HttpClient, group: String) -> Result<Self> {
        validate_group("producer", &group)?;
        Ok(Self { client, group })
    }

    /// Publish one native EventMesh message or CloudEvent and await acceptance.
    ///
    /// A conflicting HTTP `code` response header returns [`crate::Error::Protocol`].
    /// The header identifies the command, so it cannot distinguish two publishes.
    /// For deployments that can return duplicate responses, disable connection
    /// reuse with [`HttpConfig::with_publish_connection_reuse`](crate::config::HttpConfig::with_publish_connection_reuse).
    ///
    /// `Error::Server { code: 15, .. }` leaves delivery uncertain. The Java
    /// Runtime can retry the broker send ten seconds after reporting this
    /// error. For deduplication, set `biz_seq_no` and `unique_id` (`bizseqno`
    /// and `uniqueid` extensions for CloudEvents) before the first call and
    /// reuse them on retries. The SDK generates missing IDs on each call.
    ///
    /// CloudEvents use the event's own `specversion` as the `protocolversion`
    /// header. The EventMesh HTTP command `version` stays at 1.0.
    /// A missing or blank `bizseqno` falls back to the gRPC `seqnum`.
    /// Encode extension integers outside the signed 32-bit range as decimal
    /// strings. Text and bytes labeled as JSON must be complete documents.
    /// Use `serde_json::json!("hello")` for a literal JSON string.
    ///
    /// Set a media type for binary CloudEvent data before publishing over HTTP.
    /// For opaque bytes use `.data("application/octet-stream", bytes)`. The SDK
    /// leaves a missing type unset. Runtime 1.12 can then treat the bytes as
    /// JSON and change the value or produce an invalid webhook body.
    ///
    /// Runtime maps business properties to CloudEvents extensions. Names must
    /// contain only lowercase ASCII letters and digits. Invalid names return
    /// [`crate::Error::InvalidMessage`] before contacting Runtime. HTTP preserves
    /// an empty native payload on the wire, but RocketMQ rejects empty bodies.
    pub async fn publish(&self, message: impl Into<Message>) -> Result<PublishReceipt> {
        let config = self.client.config();
        let headers_for = |protocol_type, version: &str| {
            codec::build_headers(
                RequestCode::MSG_SEND_ASYNC,
                protocol_type,
                version,
                config.identity(),
                config.credentials(),
            )
        };
        let (body, headers) = match message.into() {
            Message::EventMesh(message) => {
                crate::transport::validation::validate_native_publish(&message)?;
                for key in message.properties().keys() {
                    crate::transport::validate_extension_name(key)?;
                }
                (
                    codec::encode_publish(message, &self.group)?,
                    headers_for(
                        EventMeshProtocolType::EventMeshMessage,
                        codec::NATIVE_PROTOCOL_VERSION,
                    ),
                )
            }
            #[cfg(feature = "cloud_events")]
            Message::CloudEvent(event) => {
                let headers = headers_for(
                    EventMeshProtocolType::CloudEvents,
                    event.specversion().as_str(),
                );
                (codec::encode_cloud_event(event, &self.group)?, headers)
            }
        };
        let text = self.client.post_publish(&body, &headers).await?;
        let response = codec::parse_response(&text)?;
        PublishReceipt::from_response(response, "publish failed")
    }
}
