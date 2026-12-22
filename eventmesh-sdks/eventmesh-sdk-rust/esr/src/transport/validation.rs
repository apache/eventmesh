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

//! 出站消息以及 Java 侧 CloudEvents 扩展字段的校验逻辑。
//!
//! Producer 操作会在编码前执行这些校验策略。由于编码器同时复用于 handler 回复，
//! 不能把仅限 Producer 的约束强加到共享编码器里。

use crate::{Error, EventMeshMessage, Result};

/// Java 会把 `source` 按 URI reference 解析。相对路径和 Unicode 引用都合法，
/// 但未转义的裸空格以及残缺的百分号转义是不允许的。
#[cfg(feature = "cloud_events")]
pub(super) fn validate_cloud_event_source(event: &cloudevents::Event) -> Result<()> {
    use cloudevents::AttributesReader;

    fluent_uri::IriRef::parse(event.source().as_str())
        .map(|_| ())
        .map_err(|_| {
            Error::InvalidMessage("CloudEvent source must be a valid URI reference".into())
        })
}

/// Java 的结构化 CloudEvents 读取器和 Protobuf 绑定都要求整数扩展必须是
/// 有符号 32 位整数，绝不能静默截断或篡改业务 ID。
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

/// 在协议特定转换（例如 TCP 请求 TTL 处理）之后调用。
/// 结构化 CloudEvents 默认会把 `Data::String` 编成 JSON 字符串、把 `Data::Binary`
/// 编成 Base64，而 Java 侧会把 JSON 类型的 payload 字节直接当成 JSON 文档解析。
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

/// CloudEvents builder 不会拦截可能生成重复 JSON key 或遮蔽 Protobuf 属性的扩展名，
/// 这里需要主动检查。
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

/// Runtime 会把自定义属性转成 Java 的 CloudEvent 扩展字段。
/// 只在编码出站时做校验，这样收到的 key 仍能原样读取，不会被擅自改名。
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
