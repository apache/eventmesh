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

//! Validation for outbound messages and Java CloudEvents extensions.
//!
//! Producer operations apply these policies before encoding. Shared encoders
//! also serve handler replies and must not impose producer-only restrictions.

use crate::{Error, EventMeshMessage, Result};

/// Java parses the source as a URI reference. Relative paths and Unicode
/// references are valid, but raw spaces and broken percent escapes are not.
#[cfg(feature = "cloud_events")]
pub(super) fn validate_cloud_event_source(event: &cloudevents::Event) -> Result<()> {
    use cloudevents::AttributesReader;

    fluent_uri::IriRef::parse(event.source().as_str())
        .map(|_| ())
        .map_err(|_| {
            Error::InvalidMessage("CloudEvent source must be a valid URI reference".into())
        })
}

/// Java's structured CloudEvents reader and the protobuf binding both require
/// signed 32-bit integer extensions. Never truncate or change a business ID.
#[cfg(feature = "cloud_events")]
pub(super) fn integer_extension(key: &str, value: i64) -> Result<i32> {
    i32::try_from(value).map_err(|_| {
        Error::InvalidMessage(format!(
            "CloudEvent integer extension {key:?} value {value} is outside the int32 range. Use a decimal string for wider values"
        ))
    })
}

#[cfg(feature = "cloud_events")]
pub(super) fn is_json_content_type(content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase();
    media_type == "application/json" || media_type == "text/json" || media_type.ends_with("+json")
}

#[cfg(feature = "cloud_events")]
pub(super) fn json_document(bytes: &[u8], content_type: &str) -> Result<serde_json::Value> {
    serde_json::from_slice(bytes).map_err(|error| {
        Error::InvalidMessage(format!(
            "CloudEvent data for {content_type:?} must be valid JSON ({error}). Use Data::Json for a JSON string value"
        ))
    })
}

/// Run after protocol-specific conversions such as TCP request TTL. Structured
/// CloudEvents encode Data::String as a JSON string and Data::Binary as Base64.
/// Java instead treats the decoded bytes of a JSON payload as a JSON document.
#[cfg(all(
    feature = "cloud_events",
    any(feature = "http-client", feature = "tcp")
))]
pub(super) fn prepare_structured_event(event: &mut cloudevents::Event) -> Result<()> {
    use cloudevents::{event::ExtensionValue, AttributesReader, Data};

    validate_cloud_event_source(event)?;
    for (key, value) in event.iter_extensions() {
        if let ExtensionValue::Integer(value) = value {
            integer_extension(key, *value)?;
        }
    }
    if let Some(content_type) = event
        .datacontenttype()
        .filter(|ty| is_json_content_type(ty))
    {
        let bytes = match event.data() {
            Some(Data::String(text)) => text.as_bytes(),
            Some(Data::Binary(bytes)) => bytes.as_slice(),
            Some(Data::Json(_)) | None => return Ok(()),
        };
        let json = json_document(bytes, content_type)?;
        event.set_data_unchecked(Data::Json(json));
    }
    Ok(())
}

/// The CloudEvents builder accepts extensions even when they would create
/// duplicate JSON keys or shadow a protobuf attribute.
#[cfg(feature = "cloud_events")]
fn is_cloud_event_field(event: &cloudevents::Event, key: &str) -> bool {
    use cloudevents::{event::SpecVersion, AttributesReader};

    let version = event.specversion();
    version.attribute_names().contains(&key)
        || matches!(key, "data" | "data_base64")
        || (version == SpecVersion::V03 && key == "datacontentencoding")
}

#[cfg(feature = "cloud_events")]
pub(crate) fn validate_cloud_event_extension(event: &cloudevents::Event, key: &str) -> Result<()> {
    if is_cloud_event_field(event, key) {
        return Err(Error::InvalidMessage(format!(
            "CloudEvent extension {key:?} conflicts with an envelope field"
        )));
    }
    validate_extension_name(key)
}

/// Runtime converts custom properties to Java CloudEvent extensions. Validate
/// only at encoding time so a received key stays readable and is never renamed.
pub(crate) fn validate_extension_name(key: &str) -> Result<()> {
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Err(Error::InvalidMessage(format!(
            "invalid CloudEvents extension name {key:?}, expected lowercase ASCII letters or digits"
        )));
    }
    Ok(())
}

pub(crate) fn validate_native_publish(message: &EventMeshMessage) -> Result<()> {
    if message.ttl_millis().is_some_and(|ttl| ttl <= 0) {
        return Err(Error::InvalidMessage(
            "ttl must be a positive number of milliseconds".into(),
        ));
    }
    Ok(())
}

#[cfg(any(feature = "grpc", feature = "tcp"))]
pub(crate) fn validate_nonempty_publish(message: &EventMeshMessage) -> Result<()> {
    validate_native_publish(message)?;
    if message.content().is_empty() {
        return Err(Error::InvalidMessage("content is required".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
