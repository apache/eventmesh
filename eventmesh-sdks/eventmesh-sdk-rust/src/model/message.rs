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

//! 面向用户的核心原生消息类型。

use std::collections::HashMap;
use std::fmt;

use super::delivery::DeliveryContext;
use crate::common::metadata::{is_reserved_property, MSG_TYPE};
use crate::error::{Error, Result};

/// EventMesh 原生消息，包含专用业务字段、用户扩展属性以及可选的只读投递上下文。
///
/// 直接对应 Java 端的 `org.apache.eventmesh.common.EventMeshMessage`，也是本 SDK 的主力消息类型；
/// 如需与 CloudEvents 互操作，可启用 `cloud_events` Feature（具体转换实现见 `transport::grpc::codec`）。
///
/// 该业务模型刻意不实现 serde：各传输层分别维护私有的线级 DTO——gRPC 使用 Protobuf，
/// HTTP 使用表单字段，TCP 则使用与 Java 兼容的 `body`/`properties` JSON 结构。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventMeshMessage {
    pub(crate) biz_seq_no: Option<String>,
    pub(crate) unique_id: Option<String>,
    pub(crate) topic: String,
    pub(crate) content: String,
    pub(crate) props: HashMap<String, String>,
    pub(crate) ttl: Option<i64>,
    pub(crate) data_content_type: Option<String>,
    pub(crate) delivery_context: Option<Box<DeliveryContext>>,
}

impl fmt::Display for EventMeshMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventMeshMessage")
            .field("topic", &self.topic)
            .field("biz_seq_no", &self.biz_seq_no)
            .field("unique_id", &self.unique_id)
            .field("content_len", &self.content.len())
            .field("props", &self.props)
            .finish()
    }
}

impl EventMeshMessage {
    /// 使用必填字段（目标 Topic 与消息内容）构造一条原生 EventMesh 消息。
    ///
    /// 空白 Topic 会被拒绝。该模型允许保留从其他 SDK 收到的空消息体：
    /// HTTP 传输层可以编码空内容，但底层存储如 RocketMQ 可能会拒绝空消息体。
    ///
    /// ```
    /// use eventmesh::EventMeshMessage;
    ///
    /// let message = EventMeshMessage::new("orders", "created")?
    ///     .with_unique_id("123")
    ///     .with_biz_seq_no("456")
    ///     .with_ttl_millis(5000)
    ///     .with_property("tenant", "west")?;
    /// assert_eq!(message.get_prop("tenant"), Some("west"));
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn new(topic: impl Into<String>, content: impl Into<String>) -> Result<Self> {
        Ok(Self {
            topic: checked_topic(topic.into())?,
            content: content.into(),
            biz_seq_no: None,
            unique_id: None,
            props: HashMap::new(),
            ttl: None,
            data_content_type: None,
            delivery_context: None,
        })
    }

    /// 将消息重定向到新的非空 Topic，并清空原有的投递上下文。
    ///
    /// 原消息的业务 ID、负载内容、媒体类型、TTL 和全部扩展属性均会保留；
    /// 如需筛选转发哪些扩展属性，可配合 [`Self::retain_properties`] 使用。
    ///
    /// ```
    /// use eventmesh::EventMeshMessage;
    ///
    /// let message = EventMeshMessage::new("orders", "created")?;
    /// let forwarded = message.retarget("orders.v2")?;
    /// assert_eq!(forwarded.topic(), "orders.v2");
    /// assert_eq!(forwarded.content(), "created");
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn retarget(mut self, topic: impl Into<String>) -> Result<Self> {
        self.topic = checked_topic(topic.into())?;
        self.delivery_context = None;
        Ok(self)
    }

    /// 设置业务流水号（`biz_seq_no`）。
    #[must_use]
    pub fn with_biz_seq_no(mut self, value: impl Into<String>) -> Self {
        self.biz_seq_no = Some(value.into());
        self
    }

    /// 设置应用层唯一标识（`unique_id`）。
    #[must_use]
    pub fn with_unique_id(mut self, value: impl Into<String>) -> Self {
        self.unique_id = Some(value.into());
        self
    }

    /// 设置 EventMesh 消息过期时间 TTL（单位：毫秒）。
    ///
    /// 发布、广播和同步请求在发送时都要求 TTL 为正数；
    /// gRPC 的 Request/Reply 还额外要求不能超过 `i32::MAX`。
    #[must_use]
    pub fn with_ttl_millis(mut self, ttl: i64) -> Self {
        self.ttl = Some(ttl);
        self
    }

    /// 设置消息负载的媒体类型（例如 `application/json`）。
    #[must_use]
    pub fn with_data_content_type(mut self, value: impl Into<String>) -> Self {
        self.data_content_type = Some(value.into());
        self
    }

    /// 返回目标 Topic。
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// 借用文本消息负载；如需零拷贝拿走所有权请使用 [`Self::into_content`]。
    pub fn content(&self) -> &str {
        &self.content
    }

    /// 消费当前消息并零拷贝返回其文本负载，其余字段（含投递上下文）会被直接丢弃。
    ///
    /// ```
    /// use eventmesh::EventMeshMessage;
    ///
    /// let message = EventMeshMessage::new("orders", "created")?;
    /// let body: String = message.into_content();
    /// assert_eq!(body, "created");
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn into_content(self) -> String {
        self.content
    }

    /// 返回可选的业务流水号。原生 gRPC 与 TCP 优先读取非空的 `seqnum`，其次回退到 `bizseqno`；
    /// HTTP 则依次检查表单中的 `bizseqno`、`extFields.bizseqno` 与 `extFields.seqnum`。
    pub fn biz_seq_no(&self) -> Option<&str> {
        self.biz_seq_no.as_deref()
    }

    /// 返回可选的应用层唯一 ID。
    pub fn unique_id(&self) -> Option<&str> {
        self.unique_id.as_deref()
    }

    /// 返回消息负载的媒体类型（若有）。注意即使发布端设置过该字段，原生 HTTP 回调也可能不会带回。
    pub fn data_content_type(&self) -> Option<&str> {
        self.data_content_type.as_deref()
    }

    /// 查看入站投递附带的协议与路由元数据。
    ///
    /// 本地新建的消息不包含投递上下文。发布消息时会忽略该字段；
    /// 仅在消费者发送回复时，SDK 会在内部用它恢复路由关联。
    pub fn delivery_context(&self) -> Option<&DeliveryContext> {
        self.delivery_context.as_deref()
    }

    /// 返回应用扩展属性及收到的扩展字段（包括存储插件写入的字段）；
    /// EventMesh 自身的协议元数据则存放在 [`Self::delivery_context`] 中。
    pub fn properties(&self) -> &HashMap<String, String> {
        &self.props
    }

    /// 返回可选的 EventMesh TTL（单位：毫秒）。
    ///
    /// TTL 仅保存在这个专用字段里，不会从扩展属性中读取；
    /// Runtime 的具体超时语义取决于所使用的传输协议。
    pub fn ttl_millis(&self) -> Option<i64> {
        self.ttl
    }

    /// 插入或覆盖一条扩展属性。
    ///
    /// `ttl`、`cluster` 等 EventMesh 保留键名会返回 [`crate::Error::InvalidArgument`]。
    /// 存储插件属性会被 SDK 透传，其语义由目标存储决定。
    /// Java TCP 常用的 `msgtype` 允许在新发 TCP 消息上显式设置，收到的值仍放在投递上下文中；
    /// HTTP 和 gRPC 在发送新消息时会忽略 `msgtype`。
    /// 当面向 Java Runtime 编码 CloudEvents 扩展时，键名必须是非空的小写 ASCII 字母与数字组合。
    pub fn set_prop(
        &mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<&mut Self> {
        let key = key.into();
        validate_property_key(&key)?;
        self.props.insert(key, value.into());
        Ok(self)
    }

    /// 按键名读取扩展属性。
    pub fn get_prop(&self, key: &str) -> Option<&str> {
        self.props.get(key).map(|s| s.as_str())
    }

    /// 移除指定扩展属性，若原先存在则返回旧值。
    ///
    /// TTL 等专用字段和入站投递上下文不受影响。
    ///
    /// ```
    /// use eventmesh::EventMeshMessage;
    ///
    /// let mut message = EventMeshMessage::new("orders", "created")?
    ///     .with_property("tenant", "west")?;
    /// assert_eq!(message.remove_prop("tenant").as_deref(), Some("west"));
    /// assert_eq!(message.remove_prop("tenant"), None);
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn remove_prop(&mut self, key: &str) -> Option<String> {
        self.props.remove(key)
    }

    /// 仅保留使 `keep` 返回 `true` 的扩展属性。
    ///
    /// 适合在转发收到的消息或基于原请求构造回复前过滤不需要的扩展字段；
    /// 专用字段与投递上下文保持不变。
    ///
    /// ```
    /// use eventmesh::EventMeshMessage;
    ///
    /// let mut message = EventMeshMessage::new("orders", "created")?
    ///     .with_property("tenant", "west")?
    ///     .with_property("internal", "local")?;
    /// message.retain_properties(|key, _| key == "tenant");
    /// assert_eq!(message.get_prop("tenant"), Some("west"));
    /// assert_eq!(message.get_prop("internal"), None);
    /// # Ok::<(), eventmesh::Error>(())
    /// ```
    pub fn retain_properties(&mut self, mut keep: impl FnMut(&str, &str) -> bool) {
        self.props.retain(|key, value| keep(key, value));
    }

    /// 链式插入或覆盖一条扩展属性并返回消息本身。
    ///
    /// 与 [`Self::set_prop`] 一样，传入保留键名会返回 [`crate::Error::InvalidArgument`]。
    pub fn with_property(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self> {
        self.set_prop(key, value)?;
        Ok(self)
    }
}

fn validate_property_key(key: &str) -> Result<()> {
    if key != MSG_TYPE && is_reserved_property(key) {
        return Err(Error::InvalidArgument(format!(
            "{key:?} is reserved message/transport metadata, not a business property"
        )));
    }
    Ok(())
}

fn checked_topic(topic: String) -> Result<String> {
    if topic.trim().is_empty() {
        return Err(Error::InvalidMessage("topic is required".into()));
    }
    Ok(topic)
}

#[cfg(test)]
mod tests;
