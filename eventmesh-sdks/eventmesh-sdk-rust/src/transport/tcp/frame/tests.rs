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

use super::*;

#[test]
fn hello_preserves_representable_process_ids() {
    use crate::config::{Endpoint, Identity, TcpConfig};

    let endpoint = Endpoint::new("127.0.0.1", 10_000).unwrap();
    for pid in [i32::MIN, 0, 42, i32::MAX] {
        let config = TcpConfig::new(endpoint.clone())
            .with_identity(Identity::default().with_process_id(pid.to_string()));
        assert_eq!(UserAgent::from_role(&config, "g", "pub").unwrap().pid, pid);
    }
}

/// The Java runtime (Jackson default) serializes `Command` as its enum
/// constant *name string*, not an ordinal. We must emit the same on the wire.
#[test]
fn command_serializes_as_java_enum_name_string() {
    let header = Header::new(Command::HelloResponse, "seq-1");
    let json = serde_json::to_string(&header).unwrap();
    assert!(
        json.contains("\"cmd\":\"HELLO_RESPONSE\""),
        "expected cmd serialized as the Java enum name string, got: {json}"
    );
    assert!(
        !json.contains("\"cmd\":3"),
        "cmd must NOT be serialized as a number, got: {json}"
    );
}

/// The Java server's HELLO response arrives as `{"cmd":"HELLO_RESPONSE",...}`;
/// the Rust client must be able to decode it.
#[test]
fn decodes_java_wire_format_string_cmd() {
    let json = r#"{"cmd":"HELLO_RESPONSE","code":0,"seq":"seq-1"}"#;
    let header: Header = serde_json::from_str(json).unwrap();
    assert_eq!(header.cmd, Command::HelloResponse);
}

#[test]
fn rejects_commands_that_java_does_not_emit() {
    for command in ["18", "-1", "256", "\"UNKNOWN\""] {
        let json = format!(r#"{{"cmd":{command},"code":0,"seq":"seq-1"}}"#);
        assert!(serde_json::from_str::<Header>(&json).is_err());
    }
}

#[test]
fn preserves_java_log_command_spelling() {
    for (command, name) in [
        (Command::SysLogToLogServer, "SYS_LOG_TO_LOGSERVER"),
        (Command::TraceLogToLogServer, "TRACE_LOG_TO_LOGSERVER"),
    ] {
        let json = serde_json::to_string(&command).unwrap();
        assert_eq!(json, format!("\"{name}\""));
        assert_eq!(serde_json::from_str::<Command>(&json).unwrap(), command);
    }
}

/// Server-initiated frames (`SERVER_GOODBYE_REQUEST`, `REDIRECT_TO_CLIENT`)
/// are built by the Java runtime with `seq = null`, which Jackson omits on
/// the wire. We must accept those frames rather than rejecting them for a
/// missing required field before `handle_inbound` can send the
/// `SERVER_GOODBYE_RESPONSE`.
#[test]
fn accepts_missing_seq_for_server_initiated_frames() {
    for cmd_name in ["SERVER_GOODBYE_REQUEST", "REDIRECT_TO_CLIENT"] {
        let json = format!(r#"{{"cmd":"{cmd_name}","code":0}}"#);
        let header: Header = serde_json::from_str(&json)
            .unwrap_or_else(|e| panic!("failed to decode {cmd_name} frame without seq: {e}"));
        assert_eq!(serde_json::to_value(header.cmd).unwrap(), cmd_name);
        assert_eq!(header.seq, None, "{cmd_name} seq should be absent");
    }
}

/// A header with a seq still round-trips it as `Some`.
#[test]
fn present_seq_decodes_as_some_and_is_omitted_when_none() {
    let with_seq = r#"{"cmd":"HELLO_RESPONSE","code":0,"seq":"seq-1"}"#;
    let header: Header = serde_json::from_str(with_seq).unwrap();
    assert_eq!(header.seq.as_deref(), Some("seq-1"));
    // Serializing a None-seq header must omit the field (matches Java
    // JsonUtils, which skips nulls).
    let none_seq = Header {
        cmd: Command::ServerGoodbyeRequest,
        code: 0,
        desc: None,
        seq: None,
        properties: HashMap::new(),
    };
    let json = serde_json::to_string(&none_seq).unwrap();
    assert!(
        !json.contains("seq"),
        "None seq should be omitted, got: {json}"
    );
}

/// `RedirectInfo` must carry `ip`/`port` (the Java
/// `org.apache.eventmesh.common.protocol.tcp.RedirectInfo` wire shape), not
/// a synthetic `redirect_to`. The runtime serializes it via Jackson with
/// these exact field names; any other shape would make serde silently drop
/// the redirect target on decode.
#[test]
fn redirect_info_round_trips_java_wire_shape() {
    let java_json = r#"{"ip":"10.0.0.5","port":10000}"#;
    let ri: RedirectInfo = serde_json::from_str(java_json).expect("decode RedirectInfo");
    assert_eq!(ri.ip, "10.0.0.5");
    assert_eq!(ri.port, 10000);

    // Re-serialize and ensure the field names match the Java wire format.
    let out = serde_json::to_string(&ri).unwrap();
    assert!(
        out.contains("\"ip\":\"10.0.0.5\""),
        "expected ip field on the wire, got: {out}"
    );
    assert!(
        out.contains("\"port\":10000"),
        "expected port field on the wire, got: {out}"
    );
    assert!(
        !out.contains("redirect_to"),
        "must NOT emit a redirect_to field, got: {out}"
    );
}

/// Missing `ip`/`port` default (mirrors Jackson populating `null`/`0` for
/// an absent field rather than rejecting the frame).
#[test]
fn redirect_info_defaults_missing_fields() {
    let ri: RedirectInfo = serde_json::from_str("{}").expect("decode empty RedirectInfo");
    assert_eq!(ri.ip, "");
    assert_eq!(ri.port, 0);
}
