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

//! Public, pattern-matchable error type for the SDK.

use std::time::Duration;

// Preserve the source chain without making transport crates part of the API.
type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Control operation a TCP consumer was restoring after reconnect.
#[cfg(feature = "tcp")]
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TcpReplayOperation {
    /// Restore a previously confirmed subscription.
    Subscribe {
        /// Topic of the subscription that failed.
        topic: String,
    },
    /// Start listening before restoring subscriptions.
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

/// All errors produced by the EventMesh SDK.
///
/// The type is intentionally public and pattern-matchable.  Protocol adapters
/// translate their implementation-specific failures into these variants so a
/// caller never needs to depend on tonic, reqwest, or the TCP frame format.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A client configuration problem (missing field, bad URL, ...).
    #[error("config error: {0}")]
    Config(String),

    /// Application processing failed. The underlying error is available via
    /// [`std::error::Error::source`]. Use [`Self::handler`] with `map_err`.
    #[error("message handler failed: {0}")]
    Handler(#[source] BoxError),

    /// The caller supplied an invalid message or argument.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// A gRPC status. Match the numeric code independently of the peer's text.
    #[cfg(feature = "grpc")]
    #[error("grpc error ({code}): {message}")]
    Grpc {
        /// Numeric gRPC status code, e.g. 14 for UNAVAILABLE.
        code: i32,
        /// Status description returned by the peer.
        message: String,
        /// Original status, including details and any underlying transport error.
        #[source]
        source: BoxError,
    },

    /// A gRPC transport layer (channel/connect) error.
    #[cfg(feature = "grpc")]
    #[error("grpc transport error: {0}")]
    GrpcTransport(#[source] BoxError),

    /// HTTP transport failure without an HTTP response.
    #[error("http transport error: {0}")]
    HttpTransport(#[source] BoxError),

    /// A failed HTTP response.
    #[error("http error: status {status}: {message}")]
    Http {
        /// HTTP response status code.
        status: u16,
        /// Response body or explanation of why the body could not be read.
        message: String,
        /// Body read failure, absent for a complete non-success response.
        #[source]
        source: Option<BoxError>,
    },

    /// A TCP transport error.
    #[error("tcp error: {0}")]
    Tcp(String),

    /// The server redirected this TCP session. The SDK does not follow redirects.
    #[cfg(feature = "tcp")]
    #[error("server redirected TCP session to {ip}:{port}")]
    TcpRedirect {
        /// Server-advertised target address.
        ip: String,
        /// Server-advertised target port.
        port: u16,
    },

    /// TCP recovery exhausted its retries while connecting or exchanging HELLO.
    /// An earlier delivery or heartbeat failure takes precedence when available.
    #[cfg(feature = "tcp")]
    #[error("TCP reconnect failed after {attempts} attempts: {source}")]
    TcpReconnect {
        /// Reconnect attempts since the last fully restored session.
        attempts: usize,
        /// Error from the last connection or HELLO attempt.
        #[source]
        source: Box<Error>,
    },

    /// A TCP consumer could not restore its subscriptions after reconnect.
    #[cfg(feature = "tcp")]
    #[error("TCP {operation} after reconnect failed: {source}")]
    TcpReplay {
        /// Control operation being replayed, including the topic for SUBSCRIBE.
        operation: TcpReplayOperation,
        /// Original transport or server error.
        #[source]
        source: Box<Error>,
    },

    /// The caller must resolve these gRPC webhook registrations explicitly.
    #[cfg(feature = "grpc")]
    #[error("gRPC webhook registration outcome unknown for topics {topics:?}")]
    UnconfirmedSubscriptions {
        /// Topics for which a registration may have taken effect remotely.
        topics: Vec<String>,
    },

    /// Serialization / deserialization failure.
    #[error("codec error: {0}")]
    Codec(#[from] serde_json::Error),

    /// A message failed validation during construction, decoding, or sending.
    #[error("invalid message: {0}")]
    InvalidMessage(String),

    /// An operation did not complete within its timeout.
    #[error("operation timed out after {0:?}")]
    Timeout(Duration),

    /// A protocol adapter rejected or could not encode a wire-level value.
    #[error("{transport} protocol error: {message}")]
    Protocol {
        /// The protocol that produced the error (for example `grpc` or `tcp`).
        transport: &'static str,
        /// A stable, human-readable explanation.
        message: String,
    },

    /// The EventMesh server returned a non-success response code.
    /// Interpret it in the context of the protocol and operation. For example,
    /// HTTP publish code 15 can precede a successful Runtime retry.
    #[error("server error: code={code} message={message}")]
    Server {
        /// EventMesh server response code.
        code: i32,
        /// Error description returned by the EventMesh server.
        message: String,
    },

    /// Low-level I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// A channel (mpsc/oneshot) was closed, e.g. the connection task exited.
    #[error("channel closed: {0}")]
    ChannelClosed(String),

    /// The operation is not supported by the active transport.
    #[error("unsupported operation: {0}")]
    Unsupported(String),

    /// Both an operation and the subsequent shutdown failed.
    ///
    /// For example, an HTTP consumer may fail to unregister its remote
    /// subscriptions and then also fail while joining a background task.
    #[error("cleanup failed: operation error: {operation}; shutdown error: {shutdown}")]
    Cleanup {
        /// Primary failure, also available through the standard error chain.
        #[source]
        operation: Box<Error>,
        /// Failure encountered while stopping or joining background work.
        shutdown: Box<Error>,
    },
}

/// Convenience `Result` alias used throughout the SDK.
pub type Result<T> = std::result::Result<T, Error>;

/// Combine the result of an operation with the result of its cleanup.
///
/// Pass both results after running cleanup, even when the operation failed.
/// Successful cleanup preserves the operation's value or error. If both
/// fail, [`Error::Cleanup`] retains the operation as its source and the
/// cleanup failure as `shutdown`.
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
    /// Wrap a business failure without classifying it as a transport failure.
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
mod tests {
    use super::*;

    #[test]
    fn cleanup_result_preserves_one_or_both_failures() {
        assert_eq!(combine_cleanup_results(Ok("done"), Ok(())).unwrap(), "done");

        let operation_only: Result<()> =
            combine_cleanup_results(Err(Error::InvalidArgument("unregister".into())), Ok(()));
        assert!(matches!(
            operation_only,
            Err(Error::InvalidArgument(message)) if message == "unregister"
        ));

        let shutdown_only =
            combine_cleanup_results(Ok(()), Err(Error::ChannelClosed("join".into())));
        assert!(matches!(
            shutdown_only,
            Err(Error::ChannelClosed(message)) if message == "join"
        ));

        let both: Result<()> = combine_cleanup_results(
            Err(Error::InvalidArgument("unregister".into())),
            Err(Error::ChannelClosed("join".into())),
        );
        match both {
            Err(Error::Cleanup {
                operation,
                shutdown,
            }) => {
                assert!(matches!(
                    *operation,
                    Error::InvalidArgument(ref message) if message == "unregister"
                ));
                assert!(matches!(
                    *shutdown,
                    Error::ChannelClosed(ref message) if message == "join"
                ));
            }
            other => panic!("expected combined cleanup error, got {other:?}"),
        }
    }
}
