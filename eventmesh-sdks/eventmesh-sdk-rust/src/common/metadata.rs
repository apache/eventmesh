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

//! Classification of reserved EventMesh wire attributes.

use super::ProtocolKey;

/// Runtime supplies this field on HTTP deliveries. Java TCP producers also
/// set it explicitly on new messages, independently of the reply route.
pub(crate) const MSG_TYPE: &str = "msgtype";

/// Runtime can include these credentials in the first delivery.
pub(crate) const SENSITIVE_KEYS: [&str; 2] = ["passwd", "token"];

pub(crate) fn is_sensitive(key: &str) -> bool {
    SENSITIVE_KEYS.contains(&key)
}

/// Classification of wire attributes outside the native message fields.
/// Only the current request can supply the reply route. Storage locations
/// describe the original delivery and must never be copied to a new frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WireAttribute {
    Transport,
    Storage,
    ReplyRoute,
    Other,
}

// Match exact names so business keys such as "requestid" remain available.
pub(crate) fn classify(key: &str) -> WireAttribute {
    match key {
        ProtocolKey::PROTOCOL_TYPE | ProtocolKey::PROTOCOL_VERSION | ProtocolKey::PROTOCOL_DESC | "code" | "version" | "env"
        | "idc" | "ip" | "pid" | "sys" | "username" | "language"
        // Runtime reads timeout as the HTTP push deadline, independently of ttl.
        | "producergroup" | "timeout" => WireAttribute::Transport,
        _ if is_sensitive(key) => WireAttribute::Transport,
        "queueid"
        | "queueoffset"
        | "destination"
        | "messageid"
        // RocketMQ maps UNIQ_KEY to this exact name and restores it on send.
        // Other broker properties such as keys and tags are application-owned.
        | "uniq99key"
        // The RocketMQ plugin restores DELAY and TRAN_MSG on send. Replaying
        // them can postpone delivery or start a transaction without a commit.
        | "delay"
        | "tran99msg"
        // WAIT controls whether RocketMQ waits for storage confirmation.
        | "wait"
        | "bornhost"
        | "borntimestamp"
        | "storehost"
        | "storetimestamp"
        | "storetime"
        | "store99time"
        | "leave99time"
        | "min99offset"
        | "max99offset"
        | "consume99start99time"
        // RocketMQ retry and delay-queue context belongs to the old delivery.
        | "retry99topic"
        | "origin99message99id"
        | "reconsume99time"
        | "max99reconsume99times"
        | "real99topic"
        | "real99qid"
        | "eventmeshsendbacktimes"
        | "eventmeshsendbackip" => WireAttribute::Storage,
        "cluster"
        | "consumergroup"
        | "url"
        | "clienttype"
        | "submessagetype"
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
        | "rspreceiveeventmeship"
        | "correlation99id"
        | "reply99to99client"
        | "arrive99time"
        | "push99reply99time"
        | "msg99type" => WireAttribute::ReplyRoute,
        _ => WireAttribute::Other,
    }
}

pub(crate) fn is_reserved_property(key: &str) -> bool {
    classify(key) != WireAttribute::Other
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
                | "subscription_reply"
        )
}
