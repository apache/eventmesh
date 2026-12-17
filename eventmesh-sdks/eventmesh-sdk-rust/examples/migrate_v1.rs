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

//! Read JSON persisted with eventmesh 1.9.0. Run with `cargo run --example migrate_v1`.
//! The application owns the storage schema and decides which properties to republish.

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
    // Keep the original creation time in the application for auditing.
    original_create_time_ms: u64,
    delivery_metadata: HashMap<String, String>,
}

// The 1.9 gRPC decoder also copied attributes into prop. Never guess which
// value to use if a stored field and its wire representation disagree.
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
    // A flattened CloudEvent needs its original envelope to be replayed.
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
        // 1.9 wrapped the content in Any.value. Even if those bytes also
        // parse as a complete Any, decoding them would change the payload.
        if media_type == "application/protobuf" {
            return Err("legacy Any.value needs an explicit protobuf conversion".into());
        }
        message = message.with_data_content_type(media_type);
    }

    // Adapt this mapping to your schema. Quarantine unknown names until
    // their owner confirms how to handle them. RocketMQ interprets "delay"
    // as a level, "tran99msg" as a transaction flag and "wait" as a storage setting.
    let mut delivery_metadata = HashMap::new();
    for (key, value) in prop {
        let target = match key.as_str() {
            "order_id" | "orderid" => "orderid",
            "region" => "region",
            // A stored 1.9 gRPC delivery can include the sender's credentials.
            "username" | "passwd" | "token" => continue,
            // Keep the original delivery for auditing only. These are the
            // fields seen on a normal Runtime 1.12 + RocketMQ delivery.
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
        // These bytes parse as an Any with value "A". In 1.9 all three bytes
        // were the value, so successful decoding would silently change the data.
        r#"{"topic":"orders","content":"\u0012\u0001A","prop":{"datacontenttype":"application/protobuf"},"createTime":11}"#,
        r#"{"topic":"orders","content":"hello","prop":{"datacontenttype":"application/protobuf"},"createTime":12}"#,
        // The 1.9 listener also saved CloudEvents as EventMeshMessage.
        r#"{
          "topic":"orders", "content":"created", "createTime":13,
          "prop":{"protocoltype":"cloudevents", "protocoldesc":"grpc-cloud-event",
                  "subject":"orders", "datacontenttype":"text/plain", "uniqueid":"u1", "seqnum":"s1"}
        }"#,
        // This application's own unmarked records are native messages.
        r#"{"topic":"orders","content":"shipped","prop":{},"createTime":14}"#,
    ];
    let mut migrated = Vec::new();
    let mut quarantine = Vec::new();
    for (index, record) in records.iter().enumerate() {
        match migrate(record) {
            Ok(row) => migrated.push(row),
            // Refer back to the protected source instead of copying credentials.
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
