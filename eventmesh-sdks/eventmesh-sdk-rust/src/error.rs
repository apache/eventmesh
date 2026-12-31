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

//! SDK 公开的、支持模式匹配的统一错误类型。

use std::time::Duration;

// 保留完整的底层错误链，同时避免把具体传输层 crate 暴露到公共 API 中。
type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// TCP 消费者在断线重连后正在恢复的控制操作。
#[cfg(feature = "tcp")]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TcpReplayOperation {
    /// 重新恢复一条之前已确认的订阅。
    Subscribe {
        /// 恢复失败的订阅 Topic。
        topic: String,
    },
    /// 在恢复订阅前重新发起监听（`LISTEN`）。
    Listen,
}

#[cfg(feature = "tcp")]
impl std::fmt::Display for TcpReplayOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Subscribe { topic } => write!(f, "SUBSCRIBE for topic {topic:?}"),
            Self::Listen => f.write_str("LISTEN"),
        }
    }
}

/// EventMesh SDK 产生的所有错误。
///
/// 该枚举对外公开且设计为可直接做模式匹配。各协议适配器会把底层实现相关的错误
/// 统一转换为这些变体，调用方无需直接依赖 tonic、reqwest 或 TCP 帧格式。
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// 客户端配置有误（如缺少必填项、URL 非法等）。
    #[error("config error: {0}")]
    Config(String),

    /// 业务回调处理失败。底层原始错误可通过 [`std::error::Error::source`] 获取，
    /// 推荐搭配 `map_err` 与 [`Self::handler`] 使用。
    #[error("message handler failed: {0}")]
    Handler(#[source] BoxError),

    /// 调用方传入了非法的消息或参数。
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// gRPC 状态错误。可直接按数字状态码匹配，无需依赖服务端返回的文本描述。
    #[cfg(feature = "grpc")]
    #[error("grpc error ({code}): {message}")]
    Grpc {
        /// 数字形式的 gRPC 状态码（例如 `14` 表示 `UNAVAILABLE`）。
        code: i32,
        /// 对端返回的状态描述信息。
        message: String,
        /// 原始状态对象，包含详细信息以及可能存在的底层传输错误。
        #[source]
        source: BoxError,
    },

    /// gRPC 传输层错误（如建连或 channel 故障）。
    #[cfg(feature = "grpc")]
    #[error("grpc transport error: {0}")]
    GrpcTransport(#[source] BoxError),

    /// HTTP 传输层失败，未收到任何 HTTP 响应。
    #[error("http transport error: {0}")]
    HttpTransport(#[source] BoxError),

    /// 收到非 2xx 响应，或读取 2xx 响应体时发生超时以外的错误。
    /// 读取非 2xx 响应体超时仍保留 HTTP 状态码，读取 2xx 响应体超时返回 [`Error::Timeout`]。
    #[error("http error: status {status}: {message}")]
    Http {
        /// HTTP 响应状态码。
        status: u16,
        /// 响应体内容，或在无法读取响应体时的原因说明。
        message: String,
        /// 读取响应体时的底层错误；若成功读完非 2xx 响应体则为 `None`。
        #[source]
        source: Option<BoxError>,
    },

    /// TCP 传输层错误。
    #[error("tcp error: {0}")]
    Tcp(String),

    /// 服务端重定向了当前 TCP 会话；SDK 不会自动跟随重定向。
    #[cfg(feature = "tcp")]
    #[error("server redirected TCP session to {ip}:{port}")]
    TcpRedirect {
        /// 服务端通告的目标地址。
        ip: String,
        /// 服务端通告的目标端口。
        port: u16,
    },

    /// TCP 自动恢复在建连或 `HELLO` 握手阶段耗尽了所有重试次数。
    /// 如果之前已有投递或心跳失败，会优先上报更早发生的根因错误。
    #[cfg(feature = "tcp")]
    #[error("TCP reconnect failed after {attempts} attempts: {source}")]
    TcpReconnect {
        /// 自上次会话完全恢复以来累计的重连尝试次数。
        attempts: usize,
        /// 最后一次建连或 `HELLO` 握手失败的具体错误。
        #[source]
        source: Box<Error>,
    },

    /// TCP 消费者在重连后无法恢复其已有订阅。
    #[cfg(feature = "tcp")]
    #[error("TCP {operation} after reconnect failed: {source}")]
    TcpReplay {
        /// 重放失败的控制操作（若是 `SUBSCRIBE` 还会携带对应 Topic）。
        operation: TcpReplayOperation,
        /// 底层传输错误或服务端返回的错误。
        #[source]
        source: Box<Error>,
    },

    /// gRPC Webhook 注册结果不明确，需要调用方显式处理（如手动注销或重试）。
    #[cfg(feature = "grpc")]
    #[error("gRPC webhook registration outcome unknown for topics {topics:?}")]
    UnconfirmedSubscriptions {
        /// 在服务端可能已经生效的 Topic 列表。
        topics: Vec<String>,
    },

    /// 序列化或反序列化失败。
    #[error("codec error: {0}")]
    Codec(#[from] serde_json::Error),

    /// 消息在构造、解码或发送前未通过校验。
    #[error("invalid message: {0}")]
    InvalidMessage(String),

    /// 操作未在指定超时时间内完成。
    #[error("operation timed out after {0:?}")]
    Timeout(Duration),

    /// 协议适配器拒绝或无法编码某个线级（wire-level）字段值。
    #[error("{transport} protocol error: {message}")]
    Protocol {
        /// 产生该错误的协议名称（例如 `grpc` 或 `tcp`）。
        transport: &'static str,
        /// 稳定、易读的错误原因说明。
        message: String,
    },

    /// EventMesh 服务端返回了非成功状态码。
    /// 请结合具体协议与操作语境来解读该错误，例如 HTTP 发布返回状态码 `15` 时，
    /// Runtime 后续仍可能通过重试完成投递。
    #[error("server error: code={code} message={message}")]
    Server {
        /// EventMesh 服务端返回的错误码。
        code: i32,
        /// EventMesh 服务端返回的错误描述。
        message: String,
    },

    /// 底层 I/O 错误。
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// 内部通信通道（mpsc / oneshot）已关闭，通常是后台连接任务已经退出。
    #[error("channel closed: {0}")]
    ChannelClosed(String),

    /// 当前启用的传输协议不支持该操作。
    #[error("unsupported operation: {0}")]
    Unsupported(String),

    /// 主操作和随后的清理关闭流程均发生了失败。
    ///
    /// 例如 HTTP 消费者在向服务端注销订阅失败后，回收后台任务时又遇到了错误。
    #[error("cleanup failed: operation error: {operation}; shutdown error: {shutdown}")]
    Cleanup {
        /// 主操作失败的错误，同时也是标准错误链的 `source`。
        #[source]
        operation: Box<Error>,
        /// 停止或等待后台任务退出时遇到的错误。
        shutdown: Box<Error>,
    },
}

/// SDK 全局通用的 `Result` 类型别名。
pub type Result<T> = std::result::Result<T, Error>;

/// 合并主操作结果与后续清理结果。
///
/// 即使主操作失败，也应先执行清理再把两个结果传入此函数：
/// 清理成功时，原样保留主操作的返回值或错误；
/// 主操作成功而清理失败时，返回清理错误；
/// 两者均失败时，返回 [`Error::Cleanup`]，并将主操作错误作为 `source`、清理错误作为 `shutdown`。
pub fn combine_cleanup_results<T>(operation: Result<T>, shutdown: Result<()>) -> Result<T> {
    match (operation, shutdown) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(error),
        (Err(operation), Err(shutdown)) => Err(Error::Cleanup {
            operation: Box::new(operation),
            shutdown: Box::new(shutdown),
        }),
    }
}

impl Error {
    /// 将业务层错误包装为 [`Error::Handler`]，避免被误判为传输层故障。
    ///
    /// ```
    /// use eventmesh::Error;
    /// use std::error::Error as _;
    ///
    /// let failure = "not an integer".parse::<u64>().map_err(Error::handler).unwrap_err();
    /// assert!(failure.source().unwrap().is::<std::num::ParseIntError>());
    /// ```
    pub fn handler(source: impl Into<BoxError>) -> Self {
        Self::Handler(source.into())
    }
}

#[cfg(feature = "grpc")]
impl From<tonic::Status> for Error {
    fn from(status: tonic::Status) -> Self {
        Self::Grpc {
            code: status.code().into(),
            message: status.message().to_owned(),
            source: Box::new(status),
        }
    }
}

#[cfg(feature = "grpc")]
impl From<tonic::transport::Error> for Error {
    fn from(err: tonic::transport::Error) -> Self {
        Self::GrpcTransport(Box::new(err))
    }
}

#[cfg(test)]
mod tests;
