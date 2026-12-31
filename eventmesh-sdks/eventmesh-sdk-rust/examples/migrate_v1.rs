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

//! 读取并迁移通过 eventmesh 1.9.0 持久化的 JSON 数据，可执行 `cargo run --example migrate_v1` 运行。
//! 存储结构由业务方自行定义，并由业务方决定哪些属性需要随消息重新发布。

use std::collections::HashMap;
use std::error::Error;

use eventmesh::EventMeshMessage;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredV1 {
    biz_seq_no: Option<String>,
    unique_id: Option<String>,
    topic: Option<String>,
    content: Option<String>,
    prop: HashMap<String, String>,
    create_time: u64,
}

struct Migrated {
    message: EventMeshMessage,
    // 在业务侧保留原始创建时间，方便后续审计追踪。
    original_create_time_ms: u64,
    delivery_metadata: HashMap<String, String>,
}

// 1.9 版本的 gRPC 解码器还会把标准字段拷贝一份放进 prop。如果持久化的字段值和
// 协议层属性的值不一致，绝不能擅自猜一个，直接报错交给人工处理。
fn merge(
    mut field: Option<String>,
    prop: &mut HashMap<String, String>,
    aliases: &[&str],
) -> Result<Option<String>, Box<dyn Error>> {
    for &key in aliases {
        if let Some(value) = prop.remove(key) {
            if field.as_ref().is_some_and(|current| current != &value) {
                return Err(format!("conflicting value for prop.{key}").into());
            }
            field = Some(value);
        }
    }
    Ok(field)
}

fn migrate(json: &str) -> Result<Migrated, Box<dyn Error>> {
    let StoredV1 {
        biz_seq_no,
        unique_id,
        topic,
        content,
        mut prop,
        create_time,
    } = serde_json::from_str(json)?;
    // 被拍平存储的 CloudEvent 需要原始信封信息才能重放，不能直接当原生消息处理。
    if prop
        .get("protocoltype")
        .is_some_and(|value| value != "eventmeshmessage")
    {
        return Err("non-native record needs an explicit protocol conversion".into());
    }
    let topic = merge(topic, &mut prop, &["subject", "topic"])?.ok_or("missing topic")?;
    let mut message = EventMeshMessage::new(topic, content.ok_or("missing content")?)?;
    if let Some(seq) = merge(biz_seq_no, &mut prop, &["seqnum", "bizseqno"])? {
        message = message.with_biz_seq_no(seq);
    }
    if let Some(id) = merge(unique_id, &mut prop, &["uniqueid"])? {
        message = message.with_unique_id(id);
    }
    if let Some(ttl) = prop.remove("ttl") {
        let millis = ttl.parse::<i64>()?;
        if millis <= 0 {
            return Err("publish TTL must be positive".into());
        }
        message = message.with_ttl_millis(millis);
    }
    if let Some(media_type) = prop.remove("datacontenttype") {
        // 1.9 版本直接把原始内容塞进了 Any.value。即便这些字节碰巧也能按完整的
        // Any 结构解出来，盲目解码也会把原始负载给改坏。
        if media_type == "application/protobuf" {
            return Err("legacy Any.value needs an explicit protobuf conversion".into());
        }
        message = message.with_data_content_type(media_type);
    }

    // 这里演示的导入策略是白名单制：只保留已知的业务属性。
    // SDK 会原样透传插件字段，因此重放前务必先排查未知属性。
    // 比如 RocketMQ 可能会把 delay、tran99msg 和 wait 当成 Broker 控制参数来解析。
    let mut delivery_metadata = HashMap::new();
    for (key, value) in prop {
        let target = match key.as_str() {
            "order_id" | "orderid" => "orderid",
            "region" => "region",
            // 1.9 版本落盘的 gRPC 投递记录里可能夹带发送方的认证凭据，迁移时直接丢弃。
            "username" | "passwd" | "token" => continue,
            // 以下字段仅留作原始投递审计，不随消息重发。这些都是
            // Runtime 1.12 + RocketMQ 正常投递中常见的系统元数据字段。
            "cluster"
            | "protocoldesc"
            | "protocoltype"
            | "protocolversion"
            | "producergroup"
            | "env"
            | "idc"
            | "ip"
            | "pid"
            | "sys"
            | "language"
            | "destination"
            | "messageid"
            | "queueid"
            | "queueoffset"
            | "uniq99key"
            | "bornhost"
            | "borntimestamp"
            | "storehost"
            | "storetime"
            | "storetimestamp"
            | "min99offset"
            | "max99offset"
            | "consume99start99time"
            | "reqmq2eventmeshtimestamp"
            | "reqeventmesh2ctimestamp" => {
                delivery_metadata.insert(key, value);
                continue;
            }
            _ => return Err(format!("unmapped property {key:?}").into()),
        };
        if message.get_prop(target).is_some() {
            return Err(format!("multiple properties map to {target}").into());
        }
        message.set_prop(target, value)?;
    }
    Ok(Migrated {
        message,
        original_create_time_ms: create_time,
        delivery_metadata,
    })
}

fn main() {
    let records = [
        r#"{
          "bizSeqNo":"s1", "uniqueId":null, "topic":"orders", "content":"created",
          "prop":{"seqnum":"s1", "uniqueid":"u1", "ttl":"2147483648", "datacontenttype":"text/plain",
                  "order_id":"42", "region":"east", "subject":"orders", "protocoltype":"eventmeshmessage",
                  "producergroup":"orders-pub", "username":"old-user", "passwd":"redacted", "token":"redacted",
                  "queueid":"0", "queueoffset":"8", "uniq99key":"old-broker-id"},
          "createTime":1700000000123
        }"#,
        r#"{"topic":"orders","content":null,"prop":{},"createTime":2}"#,
        r#"{"topic":" ","content":"x","prop":{},"createTime":7}"#,
        r#"{"topic":"orders","content":"x","prop":{"ttl":"0"},"createTime":3}"#,
        r#"{"topic":"orders","content":"x","prop":{"timeout":"5"},"createTime":4}"#,
        r#"{"topic":"orders","content":"x","uniqueId":"a","prop":{"uniqueid":"b"},"createTime":5}"#,
        r#"{"topic":"orders","content":"x","prop":{"order_id":"1","orderid":"2"},"createTime":6}"#,
        r#"{"topic":"orders","content":"x","prop":{"delay":"2"},"createTime":8}"#,
        r#"{"topic":"orders","content":"x","prop":{"tran99msg":"true"},"createTime":9}"#,
        r#"{"topic":"orders","content":"x","prop":{"wait":"500"},"createTime":10}"#,
        // 这三个字节刚好能解码成一个值为 "A" 的 Any，但在 1.9 里这三个字节本身就是
        // 原始值；如果直接解码成功，数据就会在不知不觉中被篡改。
        r#"{"topic":"orders","content":"\u0012\u0001A","prop":{"datacontenttype":"application/protobuf"},"createTime":11}"#,
        r#"{"topic":"orders","content":"hello","prop":{"datacontenttype":"application/protobuf"},"createTime":12}"#,
        // 1.9 的监听器也会把 CloudEvents 按 EventMeshMessage 的格式存下来。
        r#"{
          "topic":"orders", "content":"created", "createTime":13,
          "prop":{"protocoltype":"cloudevents", "protocoldesc":"grpc-cloud-event",
                  "subject":"orders", "datacontenttype":"text/plain", "uniqueid":"u1", "seqnum":"s1"}
        }"#,
        // 未标记协议类型的记录属于业务方自己的原生消息。
        r#"{"topic":"orders","content":"shipped","prop":{},"createTime":14}"#,
    ];
    let mut migrated = Vec::new();
    let mut quarantine = Vec::new();
    for (index, record) in records.iter().enumerate() {
        match migrate(record) {
            Ok(row) => migrated.push(row),
            // 仅记录隔离索引和原因，必要时回查受保护的原始数据源，避免复制敏感凭据。
            Err(reason) => quarantine.push((index, reason)),
        }
    }
    println!(
        "{} migrated, {} quarantined",
        migrated.len(),
        quarantine.len()
    );
    assert_eq!(quarantine.len(), 12);
    assert_eq!(migrated.len(), 2);
    assert_eq!(migrated[1].message.content(), "shipped");
    let row = &migrated[0];
    assert_eq!(row.original_create_time_ms, 1_700_000_000_123);
    assert_eq!(row.delivery_metadata["protocoltype"], "eventmeshmessage");
    assert_eq!(row.delivery_metadata["queueoffset"], "8");
    assert_eq!(row.delivery_metadata["uniq99key"], "old-broker-id");
    for credential in ["username", "passwd", "token"] {
        assert!(!row.delivery_metadata.contains_key(credential));
    }
    assert_eq!(row.message.topic(), "orders");
    assert_eq!(row.message.content(), "created");
    assert_eq!(row.message.biz_seq_no(), Some("s1"));
    assert_eq!(row.message.unique_id(), Some("u1"));
    assert_eq!(row.message.ttl_millis(), Some(2_147_483_648));
    assert_eq!(row.message.data_content_type(), Some("text/plain"));
    assert_eq!(row.message.get_prop("orderid"), Some("42"));
    assert_eq!(row.message.get_prop("region"), Some("east"));
    assert_eq!(row.message.properties().len(), 2);
}
