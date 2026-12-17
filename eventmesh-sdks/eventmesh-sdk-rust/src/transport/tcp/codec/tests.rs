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
fn round_trip_heartbeat() {
    let mut codec = TcpCodec::new();
    let mut buf = BytesMut::new();

    let pkg = Package::new(Header::new(Command::HeartbeatRequest, "1234567890"));
    codec.encode(pkg.clone(), &mut buf).expect("encode");

    // Frame should start with magic + version.
    assert_eq!(&buf[..9], MAGIC_FLAG);
    assert_eq!(&buf[9..13], VERSION);

    let decoded = codec.decode(&mut buf).expect("decode");
    let decoded = decoded.expect("should have a frame");

    assert_eq!(decoded.header.cmd, Command::HeartbeatRequest);
    assert_eq!(decoded.header.seq.as_deref(), Some("1234567890"));
    assert!(matches!(decoded.body, PackageBody::Empty));
    assert!(buf.is_empty(), "buffer should be fully consumed");
}

#[test]
fn outbound_limit_counts_both_length_fields() {
    let header = Header::new(Command::AsyncMessageToServer, "seq");
    let overhead = PREFIX_LEN + 8 + serde_json::to_vec(&header).unwrap().len();
    for length in [FRAME_MAX_LENGTH - 1, FRAME_MAX_LENGTH, FRAME_MAX_LENGTH + 1] {
        let package = Package::new(header.clone())
            .with_body(PackageBody::Text("x".repeat(length - overhead)));
        let mut buf = BytesMut::new();
        let result = TcpCodec.encode(package, &mut buf);
        if length <= FRAME_MAX_LENGTH {
            result.unwrap();
            assert_eq!(buf.len(), length);
            assert_eq!((&buf[PREFIX_LEN..]).get_u32() as usize, length - 8);
        } else {
            assert!(matches!(result, Err(Error::InvalidArgument(_))));
            assert!(buf.is_empty());
        }
    }
}

#[test]
fn round_trip_with_body() {
    let mut codec = TcpCodec::new();
    let mut buf = BytesMut::new();

    let pkg = Package::new(Header::new(Command::HelloRequest, "abcdefghij")).with_body(
        PackageBody::UserAgent(Box::new(UserAgent {
            env: "prod".into(),
            group: "g1".into(),
            purpose: "pub".into(),
            pid: 42,
            ..Default::default()
        })),
    );

    codec.encode(pkg, &mut buf).expect("encode");
    let decoded = codec
        .decode(&mut buf)
        .expect("decode")
        .expect("frame present");

    assert_eq!(decoded.header.cmd, Command::HelloRequest);
    match decoded.body {
        PackageBody::UserAgent(ua) => {
            assert_eq!(ua.env, "prod");
            assert_eq!(ua.group, "g1");
            assert_eq!(ua.purpose, "pub");
            assert_eq!(ua.pid, 42);
        }
        other => panic!("expected UserAgent body, got {other:?}"),
    }
}

#[test]
fn partial_frame_returns_none() {
    let mut codec = TcpCodec::new();
    let mut buf = BytesMut::new();

    let pkg = Package::new(Header::new(Command::HeartbeatRequest, "12345"));
    codec.encode(pkg, &mut buf).expect("encode");

    // Only feed the first 10 bytes.
    let mut partial = buf.split_to(10);
    let result = codec.decode(&mut partial).expect("decode partial");
    assert!(result.is_none(), "should return None for partial frame");
}

#[test]
fn invalid_magic_rejected() {
    let mut codec = TcpCodec::new();
    let mut buf = BytesMut::new();
    buf.put_slice(b"BADMAGIC!");
    buf.put_slice(VERSION);
    buf.put_i32(100);
    buf.put_i32(0);

    let result = codec.decode(&mut buf);
    assert!(result.is_err(), "should reject bad magic");
}

#[test]
fn text_body_round_trip() {
    let mut codec = TcpCodec::new();
    let mut buf = BytesMut::new();

    let json = r#"{"topic":"test","content":"hello"}"#;
    let pkg = Package::new(Header::new(Command::AsyncMessageToServerAck, "1234567890"))
        .with_body(PackageBody::Text(json.to_string()));

    codec.encode(pkg, &mut buf).expect("encode");
    let decoded = codec
        .decode(&mut buf)
        .expect("decode")
        .expect("frame present");

    match decoded.body {
        PackageBody::Text(s) => assert_eq!(s, json),
        other => panic!("expected Text body, got {other:?}"),
    }
}
