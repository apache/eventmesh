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

//! 强类型的通知回调与请求/回复回调定义。

use std::future::Future;

use crate::{Message, Result};

/// 处理单向通知消息（不发送业务回复）。
///
/// HTTP Webhook、异步 TCP 投递、TCP 生产者收到的未匹配成功响应以及纯通知类型的 gRPC 流
/// 都遵循此契约。处理完成后返回 `Ok(())`：
/// - HTTP 返回错误时会通知服务端重新投递；
/// - TCP 仅在返回 `Ok(())` 时发送 ACK；
/// - gRPC 流没有逐条 ACK 机制，返回错误会直接终止当前订阅流。
///
/// 业务层错误建议使用 [`crate::Error::handler`] 进行包装。
///
/// 形如 `|message: Message| async move { Ok(()) }` 的异步闭包会自动实现该 trait。
/// 注意 HTTP 与 gRPC 可能会并发调度回调。
///
/// ```compile_fail
/// use eventmesh::{Message, NotificationHandler};
/// fn notifications(_: impl NotificationHandler) {}
/// notifications(|message: Message| async move { Ok(message) });
/// ```
pub trait NotificationHandler: Send + Sync + 'static {
    /// 处理单条通知消息。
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

/// 处理单条请求消息并返回业务回复。
///
/// SDK 会自动根据当前请求恢复路由上下文，业务扩展属性则以返回的回复消息为准。
/// 你可以按需从请求中拷贝属性到新建的回复消息里，或者直接把原请求修改后作为回复返回；
/// 已移除的属性不会被自动补回。如果回复是 CloudEvent，省略 `subject` 时会自动沿用请求的 Topic。
///
/// 返回错误会中止 gRPC 订阅流，或导致 TCP 投递失败且不发送 ACK；是否重投取决于 Runtime 与底层存储插件。
///
/// ```
/// use eventmesh::{EventMeshMessage, Message, RequestHandler};
/// struct Ping;
/// impl RequestHandler for Ping {
///     async fn handle_request(&self, message: Message) -> eventmesh::Result<Message> {
///         let request = message.into_event_mesh()?;
///         let mut reply = EventMeshMessage::new(request.topic(), "pong")?;
///         if let Some(id) = request.get_prop("requestid") {
///             reply.set_prop("requestid", id)?;
///         }
///         Ok(reply.into())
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
    /// 处理请求并返回要发回给调用方的回复消息。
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

#[cfg(feature = "tcp")]
pub(crate) use dispatch::{check_handler, Handlers, NoHandler};

#[cfg(feature = "tcp")]
mod dispatch {
    use super::{Message, NotificationHandler, RequestHandler, Result};
    use crate::{DeliveryType, Error};

    pub(crate) fn check_handler(only: Option<DeliveryType>, kind: DeliveryType) -> Result<()> {
        if only.is_some_and(|supported| supported != kind) {
            return Err(Error::Unsupported(format!(
                "consumer has no handler for {kind} delivery"
            )));
        }
        Ok(())
    }

    // 公开构造函数在启动后台驱动任务之前就确定了可用回调类型，
    // 从而让对外暴露的消费者句柄本身保持无泛型。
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

    // TCP 对端有可能发来与当前订阅类型不匹配的帧；
    // 遇到缺失对应回调的情况应直接报错，绝不能静默 ACK。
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
