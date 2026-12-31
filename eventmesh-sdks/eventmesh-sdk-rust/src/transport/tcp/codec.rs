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

//! TCP 传输层的二进制线协议编解码器。
//!
//! 帧结构与 Java 侧的 `Codec` 完全一致：
//!
//! ```text
//! ┌─────────────┬──────────┬───────────────┬───────────────┬─────────┬────────┐
//! │ Magic Flag  │ Version  │ Package Len   │ Header Len    │ Header  │ Body   │
//! │ "EventMesh" │ "0000"   │ (i32 BE, 4B)  │ (i32 BE, 4B)  │ (JSON)  │ (bytes)│
//! │  (9 bytes)  │ (4 bytes)│               │               │         │        │
//! └─────────────┴──────────┴───────────────┴───────────────┴─────────┴────────┘
//! ```
//!
//! - **Package length** = `13 + header_len + body_len`（不包含这两个 4 字节长度字段本身）。
//! - 所有多字节整数均采用大端序（big-endian）。

use bytes::{Buf, BufMut, BytesMut};
use tokio_util::codec::{Decoder, Encoder};
use tracing::warn;

use crate::error::{Error, Result};

use super::frame::{Command, Header, Package, PackageBody, RedirectInfo, Subscription, UserAgent};

/// 魔数前缀（9 字节）。
const MAGIC_FLAG: &[u8] = b"EventMesh";

/// 协议版本号（4 字节）。
const VERSION: &[u8] = b"0000";

/// 魔数 + 版本号的总长度（9 + 4 = 13）。
const PREFIX_LEN: usize = MAGIC_FLAG.len() + VERSION.len();

/// 单帧最大长度：4 MiB。
const FRAME_MAX_LENGTH: usize = 1024 * 1024 * 4;

/// 用于编解码 EventMesh TCP 帧的 Tokio codec。
#[derive(Debug, Default)]
pub struct TcpCodec;

impl TcpCodec {
    pub fn new() -> Self {
        Self
    }
}

/// 只允许已经完整编码好的帧进入 socket 发送队列，
/// 避免本地编码失败时在流里留下半截帧。
pub(super) struct EncodedFrame(BytesMut);

impl EncodedFrame {
    pub(super) fn new(package: Package) -> Result<Self> {
        let mut bytes = BytesMut::new();
        TcpCodec.encode(package, &mut bytes)?;
        Ok(Self(bytes))
    }
}

impl Encoder<EncodedFrame> for TcpCodec {
    type Error = Error;

    fn encode(&mut self, frame: EncodedFrame, buf: &mut BytesMut) -> Result<()> {
        // Framed::send 每次写入都会立即 flush，因此空的缓冲区可以直接接管
        // 已编码字节的所有权，无需二次拷贝。
        buf.unsplit(frame.0);
        Ok(())
    }
}

impl Encoder<Package> for TcpCodec {
    type Error = Error;

    fn encode(&mut self, pkg: Package, buf: &mut BytesMut) -> Result<()> {
        // --- 序列化 header ---
        let header_bytes = serde_json::to_vec(&pkg.header)?;

        // --- 序列化 body ---
        let is_cloudevents = super::message::is_cloudevents(&pkg);

        let body_bytes = serialize_body(pkg.body, is_cloudevents)?;

        let header_len = header_bytes.len();
        let body_len = body_bytes.len();
        let total_len = PREFIX_LEN + header_len + body_len;

        // Netty 的 LengthFieldBasedFrameDecoder 会校验调整后的完整帧长，
        // 其中包含线协议长度字段里未计入的两个 4 字节长度字段。
        let frame_len = total_len + 8;
        if frame_len > FRAME_MAX_LENGTH {
            return Err(Error::InvalidArgument(format!(
                "message size {frame_len} exceeds limit {FRAME_MAX_LENGTH}"
            )));
        }

        // 预先为整帧分配足够空间。
        buf.reserve(frame_len);

        // 写入整帧数据。
        buf.put_slice(MAGIC_FLAG);
        buf.put_slice(VERSION);
        buf.put_i32(total_len as i32);
        buf.put_i32(header_len as i32);
        buf.put_slice(&header_bytes);
        if body_len > 0 {
            buf.put_slice(&body_bytes);
        }

        Ok(())
    }
}

impl Decoder for TcpCodec {
    type Item = Package;
    type Error = Error;

    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Package>> {
        // 至少需要前缀加两个长度字段，才能确定整帧大小。
        let min_header = PREFIX_LEN + 4 + 4;
        if buf.len() < min_header {
            return Ok(None);
        }

        // 先预览头部校验魔数和版本，暂不消费缓冲区。
        let magic = &buf[..MAGIC_FLAG.len()];
        if magic != MAGIC_FLAG {
            return Err(Error::Tcp(format!(
                "invalid magic flag: expected {:?}, got {:?}",
                String::from_utf8_lossy(MAGIC_FLAG),
                String::from_utf8_lossy(magic),
            )));
        }

        let version = &buf[MAGIC_FLAG.len()..PREFIX_LEN];
        if version != VERSION {
            return Err(Error::Tcp(format!(
                "invalid version: expected {:?}, got {:?}",
                String::from_utf8_lossy(VERSION),
                String::from_utf8_lossy(version),
            )));
        }

        // 读取整包长度和 header 长度。
        let total_len = (&buf[PREFIX_LEN..PREFIX_LEN + 4]).get_i32() as usize;
        let header_len = (&buf[PREFIX_LEN + 4..PREFIX_LEN + 8]).get_i32() as usize;

        if total_len > FRAME_MAX_LENGTH {
            return Err(Error::Tcp(format!(
                "frame length {total_len} exceeds limit {FRAME_MAX_LENGTH}"
            )));
        }

        let body_len = total_len
            .checked_sub(PREFIX_LEN)
            .and_then(|v| v.checked_sub(header_len))
            .ok_or_else(|| {
                Error::Tcp(format!(
                    "invalid frame: total_len={total_len}, header_len={header_len}"
                ))
            })?;

        // 线上的完整帧字节数 = 前缀 + 4 字节包长 + 4 字节头长 + header + body。
        let frame_bytes = PREFIX_LEN + 4 + 4 + header_len + body_len;
        if buf.len() < frame_bytes {
            // 数据还没收齐，继续等待后续字节。
            buf.reserve(frame_bytes - buf.len());
            return Ok(None);
        }

        // 切出整帧。
        let mut data = buf.split_to(frame_bytes);

        // 跳过前缀和两个长度字段。
        data.advance(PREFIX_LEN + 4 + 4);

        // 读取 header。
        let header: Header = if header_len > 0 {
            let hdr_data = data.copy_to_bytes(header_len);
            serde_json::from_slice(&hdr_data)?
        } else {
            // Java 侧的 `parseHeader` 在 `headerLength <= 0` 时返回 null，
            // 随后入站 handler 的 `Preconditions.checkNotNull(header)` 会抛异常并触发 `ctx.close()`。
            // 这里保持一致，直接返回错误。注意绝不能返回 `Ok(None)`：这帧数据已经通过
            // `split_to` 从 `buf` 里切走了，返回 `Ok(None)` 会让编解码器误以为“还需要更多字节”，
            // 下次调用就会把后面的 body 当成新帧头，报 `invalid magic flag` 导致流彻底错位。
            warn!("received frame with empty header");
            return Err(Error::Tcp("received frame with empty header".into()));
        };

        // 切掉 header 后，剩余部分就是当前帧的 body。
        let body = deserialize_body(&header.cmd, &data);

        Ok(Some(Package { header, body }))
    }
}

/// 将 [`PackageBody`] 序列化为字节数组。
///
/// 当 `is_cloudevents` 为 true 时，`Bytes` 变体会原样写出；
/// 其他情况则按 JSON 序列化（`Text` 变体直接转为 UTF-8 字节）。
fn serialize_body(body: PackageBody, is_cloudevents: bool) -> Result<Vec<u8>> {
    Ok(match body {
        PackageBody::Empty => Vec::new(),
        PackageBody::Bytes(b) => {
            if is_cloudevents {
                b
            } else {
                serde_json::to_vec(&b)?
            }
        }
        PackageBody::Text(s) => s.into_bytes(),
        PackageBody::UserAgent(ua) => serde_json::to_vec(ua.as_ref())?,
        PackageBody::Subscription(sub) => serde_json::to_vec(&sub)?,
        PackageBody::RedirectInfo(ri) => serde_json::to_vec(&ri)?,
    })
}

/// 根据 header 中的命令类型反序列化 body（对应 Java 的 `Codec.deserializeBody`）。
fn deserialize_body(cmd: &Command, body_bytes: &[u8]) -> PackageBody {
    if body_bytes.is_empty() {
        return PackageBody::Empty;
    }

    let body_str = match std::str::from_utf8(body_bytes) {
        Ok(s) => s.to_string(),
        Err(_) => return PackageBody::Bytes(body_bytes.to_vec()),
    };

    match cmd {
        Command::HelloRequest | Command::RecommendRequest => {
            match serde_json::from_str::<UserAgent>(&body_str) {
                Ok(ua) => PackageBody::UserAgent(Box::new(ua)),
                Err(_) => PackageBody::Text(body_str),
            }
        }
        Command::SubscribeRequest | Command::UnsubscribeRequest => {
            match serde_json::from_str::<Subscription>(&body_str) {
                Ok(sub) => PackageBody::Subscription(sub),
                Err(_) => PackageBody::Text(body_str),
            }
        }
        Command::RedirectToClient => match serde_json::from_str::<RedirectInfo>(&body_str) {
            Ok(ri) => PackageBody::RedirectInfo(ri),
            Err(_) => PackageBody::Text(body_str),
        },
        // 所有业务消息、ACK 和响应命令都作为原始文本留给上层协议解析。
        _ => PackageBody::Text(body_str),
    }
}

#[cfg(test)]
mod tests;
