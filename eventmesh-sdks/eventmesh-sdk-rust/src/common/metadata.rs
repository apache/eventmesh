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

//! EventMesh 保留的线级（wire-level）属性分类规则。

use super::ProtocolKey;

/// Runtime 在 HTTP 投递时会填充此字段；Java TCP 生产者也会在新消息上显式设置它，
/// 与回复路由逻辑相互独立。
pub(crate) const MSG_TYPE: &str = "msgtype";

/// Runtime 可能会在首次消息投递中附带这些敏感凭据字段。
pub(crate) const SENSITIVE_KEYS: [&str; 2] = ["passwd", "token"];

pub(crate) fn is_sensitive(key: &str) -> bool {
    SENSITIVE_KEYS.contains(&key)
}

/// 业务帧上各属性的归属分类。控制指令有各自的专用字段；
/// 在业务帧上下文中，`url`、`clienttype` 和 `consumergroup` 仅视为普通扩展属性。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WireAttribute {
    /// 由发送端客户端或 Runtime 负责重新填充的传输层属性。
    Transport,
    /// EventMesh 仅为单次投递记录的投递元数据。
    Delivery,
    /// 仅在回复时根据当前请求恢复的路由与链路追踪上下文。
    ReplyRoute,
    /// 随调用方提供的消息一起传输的标准字段及业务扩展属性；新建回复时不会隐式拷贝。
    Message,
}

// 精确匹配保留键名，避免误伤 `requestid` 等合法的业务自定义键。
pub(crate) fn classify(key: &str) -> WireAttribute {
    match key {
        ProtocolKey::PROTOCOL_TYPE
        | ProtocolKey::PROTOCOL_VERSION
        | ProtocolKey::PROTOCOL_DESC
        // HTTP 协议解析器会把命令头字段一并拷贝进事件属性中。
        | "code"
        | "version"
        | "env"
        | "idc"
        | "ip"
        | "pid"
        | "sys"
        | "username"
        | "language"
        | "producergroup"
        // Runtime 会将 `timeout` 作为 HTTP 推送截止时间读取，独立于 `ttl`。
        | "timeout"
        // gRPC 响应端会自行写入 `subscription_reply` 标记。
        | "submessagetype" => WireAttribute::Transport,
        _ if is_sensitive(key) => WireAttribute::Transport,
        // EventMesh Common 定义的投递字段以及 Runtime 回发重试状态字段。
        "queueid"
        | "queueoffset"
        | "destination"
        | "messageid"
        | "bornhost"
        | "borntimestamp"
        | "storehost"
        | "storetimestamp"
        | "eventmeshsendbacktimes"
        | "eventmeshsendbackip"
        // Runtime 依赖这几个时间戳来判断 TCP 重试是否过期。
        | "store99time"
        | "leave99time"
        | "arrive99time" => WireAttribute::Delivery,
        "cluster"
        | MSG_TYPE
        | "req0sys"
        | "req0ip"
        | "req0idc"
        | "req0group"
        | "rsp0sys"
        | "rsp0ip"
        | "rsp0idc"
        | "rsp0group"
        | "rsp0url"
        | "reqc2eventmeshtimestamp"
        | "reqeventmesh2mqtimestamp"
        | "reqmq2eventmeshtimestamp"
        | "reqeventmesh2ctimestamp"
        | "rspc2eventmeshtimestamp"
        | "rspeventmesh2mqtimestamp"
        | "rspmq2eventmeshtimestamp"
        | "rspeventmesh2ctimestamp"
        | "reqsendeventmeship"
        | "reqreceiveeventmeship"
        | "rspsendeventmeship"
        | "rspreceiveeventmeship" => WireAttribute::ReplyRoute,
        // Runtime 1.12 在 gRPC 和 TCP 回复中必须同时携带这两个 RocketMQ 关联字段；
        // 其余存储插件扩展则由调用方自行决定去留。
        "correlation99id" | "reply99to99client" => WireAttribute::ReplyRoute,
        _ => WireAttribute::Message,
    }
}

/// 原生消息属性与强类型字段、CloudEvents 信封字段以及 gRPC 状态字段共享同一命名空间；
/// CloudEvents 则按其规范版本和帧类型单独处理这些字段。
pub(crate) fn is_reserved_property(key: &str) -> bool {
    classify(key) != WireAttribute::Message
        || matches!(
            key,
            ProtocolKey::TTL
                | "seqnum"
                | "bizseqno"
                | "uniqueid"
                | "topic"
                | "content"
                | "datacontenttype"
                | "id"
                | "source"
                | "specversion"
                | "type"
                | "dataschema"
                | "subject"
                | "time"
                | "statuscode"
                | "responsemessage"
        )
}
