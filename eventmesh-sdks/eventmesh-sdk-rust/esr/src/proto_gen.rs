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

//! crate 内部使用的 gRPC 生成代码、类型别名及 CloudEvent 属性辅助函数。

// tonic 生成的接口会按值返回 tonic::Status，把 lint 豁免限制在生成代码边界内，不改动其签名。
#[allow(clippy::enum_variant_names, clippy::result_large_err)]
pub(crate) mod pb {
    tonic::include_proto!("org.apache.eventmesh.cloudevents.v1");
}

// ---- gRPC 传输层常用的内部类型别名 ----
pub(crate) use pb::cloud_event::cloud_event_attribute_value::Attr as PbAttr;
pub(crate) use pb::cloud_event::CloudEventAttributeValue as PbCloudEventAttributeValue;
pub(crate) use pb::cloud_event::Data as PbData;
pub(crate) use pb::consumer_service_client::ConsumerServiceClient;
pub(crate) use pb::heartbeat_service_client::HeartbeatServiceClient;
pub(crate) use pb::publisher_service_client::PublisherServiceClient;
pub(crate) use pb::CloudEvent as PbCloudEvent;
pub(crate) use pb::CloudEventBatch as PbCloudEventBatch;

/// 构造字符串类型的 CloudEvent 属性值。
pub(crate) fn attr_str(value: impl Into<String>) -> PbCloudEventAttributeValue {
    PbCloudEventAttributeValue {
        attr: Some(PbAttr::CeString(value.into())),
    }
}

/// 构造 32 位整数类型的 CloudEvent 属性值。
pub(crate) fn attr_int(value: i32) -> PbCloudEventAttributeValue {
    PbCloudEventAttributeValue {
        attr: Some(PbAttr::CeInteger(value)),
    }
}

/// 将 CloudEvent 属性值读取为字符串。EventMesh 协议属性本身只使用字符串/URI/URI-Ref 变体，
/// 这里对其余变体做防御性兼容（全程无 `unsafe`）。
pub(crate) fn attr_as_str(value: &PbCloudEventAttributeValue) -> String {
    match &value.attr {
        Some(PbAttr::CeString(s)) | Some(PbAttr::CeUri(s)) | Some(PbAttr::CeUriRef(s)) => s.clone(),
        Some(PbAttr::CeBoolean(b)) => b.to_string(),
        Some(PbAttr::CeInteger(i)) => i.to_string(),
        Some(PbAttr::CeBytes(b)) => String::from_utf8_lossy(b).into_owned(),
        Some(PbAttr::CeTimestamp(ts)) => ts.to_string(),
        None => String::new(),
    }
}
