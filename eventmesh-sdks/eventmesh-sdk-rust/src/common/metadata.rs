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

/// Ownership of attributes on business frames. Control operations use their
/// own fields. Here url, clienttype and consumergroup are ordinary extensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WireAttribute {
    /// Rebuilt by the sending client or Runtime.
    Transport,
    /// Belongs to one broker delivery. Never replay on send or reply.
    Storage,
    /// Restored only from the current request, including its tracing context.
    ReplyRoute,
    /// Standard fields and application extensions travel with the message
    /// supplied by the caller. A fresh reply gets no implicit extension copy.
    Message,
}

// Match exact names so business keys such as "requestid" remain available.
pub(crate) fn classify(key: &str) -> WireAttribute {
    match key {
        ProtocolKey::PROTOCOL_TYPE
        | ProtocolKey::PROTOCOL_VERSION
        | ProtocolKey::PROTOCOL_DESC
        // The HTTP resolvers copy command headers into the event.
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
        // Runtime reads timeout as the HTTP push deadline, independently of ttl.
        | "timeout"
        // The gRPC responder sets its own subscription_reply marker.
        | "submessagetype" => WireAttribute::Transport,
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
        | "arrive99time"
        | "push99reply99time"
        // RocketMQ's supplySysProp runs after the plugin sets MSG_TYPE=reply.
        // Restoring an old value here can turn a reply into a normal send.
        | "msg99type"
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
        | "reply99to99client" => WireAttribute::ReplyRoute,
        _ => WireAttribute::Message,
    }
}

/// Native properties also share a namespace with typed fields, the
/// CloudEvents envelope and gRPC status fields. CloudEvents handle these
/// according to their spec version and frame type.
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
