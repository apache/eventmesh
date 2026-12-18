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

/// Java Runtime（Jackson 默认行为）会把 `Command` 序列化为枚举常量的
/// 名称字符串，而不是序号；我们在协议传输格式中必须保持完全一致。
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

/// Java 服务端返回的 HELLO 响应形如 `{"cmd":"HELLO_RESPONSE",...}`，
/// Rust 客户端必须能够正确解码。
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

/// 服务端主动发起的帧（`SERVER_GOODBYE_REQUEST`、`REDIRECT_TO_CLIENT`）在
/// Java Runtime 中构造时 `seq = null`，Jackson 序列化时会直接省略该字段。
/// 我们必须兼容缺少 `seq` 的帧，不能在 `handle_inbound` 回发
/// `SERVER_GOODBYE_RESPONSE` 之前就因缺少必填字段而直接拒收。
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

/// 携带 `seq` 的 Header 仍应正常往返解码为 `Some`。
#[test]
fn present_seq_decodes_as_some_and_is_omitted_when_none() {
    let with_seq = r#"{"cmd":"HELLO_RESPONSE","code":0,"seq":"seq-1"}"#;
    let header: Header = serde_json::from_str(with_seq).unwrap();
    assert_eq!(header.seq.as_deref(), Some("seq-1"));
    // 序列化 `seq` 为 None 的 Header 时必须省略该字段
    // （与 Java JsonUtils 跳过 null 的行为一致）。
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

/// `RedirectInfo` 必须使用 `ip`/`port` 字段（对齐 Java
/// `org.apache.eventmesh.common.protocol.tcp.RedirectInfo` 的传输结构），
/// 而非自定义的 `redirect_to`。Runtime 通过 Jackson 按这两个精确字段名
/// 序列化，换用其他结构会导致 serde 解码时静默丢弃重定向目标。
#[test]
fn redirect_info_round_trips_java_wire_shape() {
    let java_json = r#"{"ip":"10.0.0.5","port":10000}"#;
    let ri: RedirectInfo = serde_json::from_str(java_json).expect("decode RedirectInfo");
    assert_eq!(ri.ip, "10.0.0.5");
    assert_eq!(ri.port, 10000);

    // 重新序列化，确认字段名与 Java 协议格式完全一致。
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

/// 缺失 `ip`/`port` 时回退到默认值（与 Jackson 对缺省字段填充 `null`/`0`
/// 而不直接拒绝整帧的行为一致）。
#[test]
fn redirect_info_defaults_missing_fields() {
    let ri: RedirectInfo = serde_json::from_str("{}").expect("decode empty RedirectInfo");
    assert_eq!(ri.ip, "");
    assert_eq!(ri.port, 0);
}
