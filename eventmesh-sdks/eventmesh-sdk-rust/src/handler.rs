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

//! Typed notification and request callbacks.

use std::future::Future;

use crate::{Message, Result};

/// Process a notification without sending a business reply.
///
/// HTTP webhooks, asynchronous TCP deliveries, unmatched TCP producer
/// responses, and notification streams use this contract. Return `Ok(())`
/// after processing. HTTP requests redelivery on failure. TCP sends its ACK
/// only on success. A gRPC stream has no per-message ACK and stops on error.
/// Use [`crate::Error::handler`] for application errors.
///
/// Async callbacks such as `|message: Message| async move { Ok(()) }` also
/// implement this trait. HTTP and gRPC may dispatch concurrently.
///
/// ```compile_fail
/// use eventmesh::{Message, NotificationHandler};
/// fn notifications(_: impl NotificationHandler) {}
/// notifications(|message: Message| async move { Ok(message) });
/// ```
pub trait NotificationHandler: Send + Sync + 'static {
    /// Handle one notification.
    fn notify(&self, message: Message) -> impl Future<Output = Result<()>> + Send;
}

impl<F, Fut> NotificationHandler for F
where
    F: Fn(Message) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<()>> + Send,
{
    fn notify(&self, message: Message) -> impl Future<Output = Result<()>> + Send {
        (self)(message)
    }
}

/// Infer the [`Message`] argument type of a notification callback.
///
/// ```
/// use eventmesh::notification_handler;
/// let handler = notification_handler(|message| async move {
///     println!("received {:?}", message.kind());
///     Ok(())
/// });
/// ```
pub fn notification_handler<F, Fut>(callback: F) -> impl NotificationHandler
where
    F: Fn(Message) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<()>> + Send,
{
    callback
}

/// Answer one request with a business message.
///
/// The SDK restores routing from the current request. Return a fresh reply
/// or echo the request. An error stops the gRPC stream or fails the TCP
/// delivery without an ACK. Redelivery depends on Runtime and storage.
///
/// ```
/// use eventmesh::{EventMeshMessage, Message, RequestHandler};
/// struct Ping;
/// impl RequestHandler for Ping {
///     async fn handle_request(&self, message: Message) -> eventmesh::Result<Message> {
///         let request = message.into_event_mesh()?;
///         Ok(EventMeshMessage::new(request.topic(), "pong")?.into())
///     }
/// }
/// ```
///
/// ```compile_fail
/// use eventmesh::{Message, RequestHandler};
/// fn requests(_: impl RequestHandler) {}
/// requests(|_: Message| async { Ok(()) });
/// ```
pub trait RequestHandler: Send + Sync + 'static {
    /// Return the reply to send for this request.
    fn handle_request(&self, request: Message) -> impl Future<Output = Result<Message>> + Send;
}

impl<F, Fut> RequestHandler for F
where
    F: Fn(Message) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Message>> + Send,
{
    fn handle_request(&self, request: Message) -> impl Future<Output = Result<Message>> + Send {
        (self)(request)
    }
}

/// Infer the [`Message`] argument type of a request callback.
///
/// ```
/// use eventmesh::{request_handler, EventMeshMessage};
/// let handler = request_handler(|message| async move {
///     let request = message.into_event_mesh()?;
///     Ok(EventMeshMessage::new(request.topic(), "pong")?.into())
/// });
/// ```
pub fn request_handler<F, Fut>(callback: F) -> impl RequestHandler
where
    F: Fn(Message) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Message>> + Send,
{
    callback
}

#[cfg(any(feature = "grpc", feature = "tcp"))]
pub(crate) use dispatch::Handlers;
#[cfg(feature = "tcp")]
pub(crate) use dispatch::{check_handler, NoHandler};

#[cfg(any(feature = "grpc", feature = "tcp"))]
mod dispatch {
    use super::{Message, NotificationHandler, RequestHandler, Result};
    use crate::{DeliveryType, Error};

    #[cfg(feature = "tcp")]
    pub(crate) fn check_handler(only: Option<DeliveryType>, kind: DeliveryType) -> Result<()> {
        if only.is_some_and(|supported| supported != kind) {
            return Err(Error::Unsupported(format!(
                "consumer has no handler for {kind} delivery"
            )));
        }
        Ok(())
    }

    // The public constructors fix the available callbacks before starting
    // the driver. The consumer handle itself stays non-generic.
    pub(crate) struct Handlers<N, R> {
        pub(crate) notifications: N,
        pub(crate) requests: R,
        only: Option<DeliveryType>,
    }

    impl<N> Handlers<N, NoHandler> {
        pub(crate) fn notifications(notifications: N) -> Self {
            Self {
                notifications,
                requests: NoHandler,
                only: Some(DeliveryType::Async),
            }
        }
    }

    impl<R> Handlers<NoHandler, R> {
        pub(crate) fn requests(requests: R) -> Self {
            Self {
                notifications: NoHandler,
                requests,
                only: Some(DeliveryType::Sync),
            }
        }
    }

    impl<N, R> Handlers<N, R> {
        pub(crate) fn both(notifications: N, requests: R) -> Self {
            Self {
                notifications,
                requests,
                only: None,
            }
        }

        pub(crate) fn only(&self) -> Option<DeliveryType> {
            self.only
        }
    }

    // A TCP peer can send a frame inconsistent with the subscription.
    // Fail that delivery instead of acknowledging a missing handler.
    pub(crate) struct NoHandler;

    impl NotificationHandler for NoHandler {
        async fn notify(&self, _: Message) -> Result<()> {
            Err(Error::Unsupported(
                "received a notification on a request-only consumer".into(),
            ))
        }
    }

    impl RequestHandler for NoHandler {
        async fn handle_request(&self, _: Message) -> Result<Message> {
            Err(Error::Unsupported(
                "received a request on a notification-only consumer".into(),
            ))
        }
    }
}
