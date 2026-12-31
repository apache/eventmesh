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

//! 附加在入站原生消息上的只读投递上下文。

use std::collections::HashMap;
use std::fmt;

/// 入站原生消息携带的 EventMesh 协议、路由与投递元数据。
///
/// 该结构仅由 SDK 解码器构建，可通过 [`crate::EventMeshMessage::delivery_context`] 读取。
/// 生产者发布消息时会完全忽略它，消费者在回复请求时则在内部依赖它自动恢复关联路由；
/// CloudEvents 消息则直接保留其标准属性和业务扩展字段。
#[derive(Clone, Default, PartialEq, Eq)]
pub struct DeliveryContext {
    pub(crate) protocol_type: Option<String>,
    pub(crate) protocol_version: Option<String>,
    pub(crate) protocol_description: Option<String>,
    pub(crate) attributes: HashMap<String, String>,
}

impl DeliveryContext {
    /// 入站消息的 EventMesh 协议方言（例如 `eventmeshmessage`）。
    pub fn protocol_type(&self) -> Option<&str> {
        self.protocol_type.as_deref()
    }

    /// 入站消息的 EventMesh 协议版本号。
    pub fn protocol_version(&self) -> Option<&str> {
        self.protocol_version.as_deref()
    }

    /// 入站消息的协议描述符（例如 `http` 或 `grpc-cloud-event`）。
    pub fn protocol_description(&self) -> Option<&str> {
        self.protocol_description.as_deref()
    }

    /// 查询入站消息中的身份、路由或其他已知协议属性。
    ///
    /// 这些值仅是本次入站投递的只读快照，不会作为后续发布的配置生效。
    /// Runtime 可能会填充 `queueid`、`queueoffset` 和 `messageid`；存储插件写入的扩展属性
    /// 放在 [`crate::EventMeshMessage::properties`] 中；解码阶段已提前剥离 `passwd` 和 `token`。
    /// 原生 HTTP 回调还会在此暴露 Runtime 请求头 `eventmeshcluster`、`eventmeship`、`eventmeshenv`
    /// 和 `eventmeshidc`（消息体里的同名属性仍保留在 [`crate::EventMeshMessage::properties`] 中）。
    /// 业务 ID、TTL 和 content type 则有各自的专用访问方法。
    pub fn attribute(&self, key: &str) -> Option<&str> {
        match key {
            "protocoltype" => self.protocol_type(),
            "protocolversion" => self.protocol_version(),
            "protocoldesc" => self.protocol_description(),
            _ => self.attributes.get(key).map(String::as_str),
        }
    }
}

impl fmt::Debug for DeliveryContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let attributes: HashMap<_, _> = self
            .attributes
            .iter()
            .map(|(key, value)| {
                (
                    key.as_str(),
                    if crate::common::metadata::is_sensitive(key) {
                        "***"
                    } else {
                        value.as_str()
                    },
                )
            })
            .collect();
        f.debug_struct("DeliveryContext")
            .field("protocol_type", &self.protocol_type)
            .field("protocol_version", &self.protocol_version)
            .field("protocol_description", &self.protocol_description)
            .field("attributes", &attributes)
            .finish()
    }
}
