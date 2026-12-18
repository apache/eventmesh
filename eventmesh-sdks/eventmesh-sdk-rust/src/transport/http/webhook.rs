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

//! 供内置 [`WebhookServer`] 使用的内部 Webhook 请求处理器。
//!
//! 本模块**不属于**公开 API，仅用于将推送体编解码器
//! （[`crate::transport::http::codec::parse_push_body`]）和 [`NotificationHandler`]
//! 组装为 axum 处理器，专供 [`WebhookServer`](crate::transport::http::server::WebhookServer)
//! 内部调用。
//!
//! 如果希望在自己的 HTTP 服务（axum、actix、原生 hyper 或其他框架）中接收推送，
//! 无需关注本模块，直接基于公开的 [`codec`](crate::transport::http::codec) 工具构建即可，
//! 具体可参考 `consumer_custom` 示例及 codec 模块文档。

use std::sync::Arc;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::Json;
use bytes::Bytes;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::transport::http::codec::{parse_push_body, WebhookReply};
use crate::transport::http::consumer::CallbackSubscription;
use crate::webhook::NotificationHandler;
use crate::Message;

/// Webhook 处理器的共享状态，持有业务消息监听器及相关上下文。
pub(crate) struct WebhookState<L: NotificationHandler> {
    listener: L,
    abort_handlers: CancellationToken,
    subscription: Option<CallbackSubscription>,
}

impl<L: NotificationHandler> WebhookState<L> {
    /// 创建包装指定监听器的共享状态。
    pub(crate) fn new(
        listener: L,
        abort_handlers: CancellationToken,
        subscription: Option<CallbackSubscription>,
    ) -> Self {
        Self {
            listener,
            abort_handlers,
            subscription,
        }
    }

    fn accepts_topic(&self, form_topic: Option<&str>, message: &Message) -> bool {
        let Some(subscription) = &self.subscription else {
            // 独立运行的 Webhook 服务端不绑定订阅注册，直接放行。
            return true;
        };
        let topic = match message {
            Message::EventMesh(message) => Some(message.topic()),
            #[cfg(feature = "cloud_events")]
            Message::CloudEvent(event) => {
                use cloudevents::AttributesReader;
                event.subject()
            }
        };
        topic.is_some_and(|topic| {
            form_topic.is_none_or(|field| field == topic)
                && subscription.topics.borrow().contains_key(topic)
        })
    }
}

/// 专供 [`WebhookServer`](crate::transport::http::server::WebhookServer) 使用的内部 axum 处理器。
///
/// 不属于公开 API。如需在自建服务中接收推送，请使用公开的
/// [`codec`](crate::transport::http::codec) 辅助工具自行实现处理器（参见 `consumer_custom` 示例）。
pub(crate) struct WebhookHandler;

impl WebhookHandler {
    /// 实际的回调处理入口：读取请求体字节，解析 form-urlencoded 推送内容，
    /// 派发给业务监听器，并返回 `{"retCode": <int>}` 格式的 JSON 应答。
    pub(crate) async fn handle<L: NotificationHandler>(
        State(state): State<Arc<WebhookState<L>>>,
        headers: HeaderMap,
        body: Bytes,
    ) -> impl IntoResponse {
        let body_str = match std::str::from_utf8(&body) {
            Ok(s) => s,
            Err(e) => {
                warn!("webhook body not UTF-8: {e}");
                return Json(WebhookReply::retry("invalid UTF-8")).into_response();
            }
        };

        let push_body = match parse_push_body(body_str) {
            Ok(b) => b,
            Err(e) => {
                warn!("webhook body parse error: {e}");
                return Json(WebhookReply::retry("form decode error")).into_response();
            }
        };

        let group = state.subscription.as_ref().map(|s| s.group.as_str());
        let msg = match push_body.to_message_for_group(&headers, group) {
            Ok(m) => m,
            Err(e) => {
                error!("webhook message decode error: {e}");
                return Json(WebhookReply::retry("message decode error")).into_response();
            }
        };

        if !state.accepts_topic(push_body.topic.as_deref(), &msg) {
            return Json(WebhookReply::retry("topic is not subscribed")).into_response();
        }

        debug!("webhook received a message");

        let result = tokio::select! {
            biased;
            _ = state.abort_handlers.cancelled() => {
                return Json(WebhookReply::retry("consumer dropped")).into_response();
            }
            // 连同 Future 的构造过程一起延迟，防止处理器在返回 Future 前就同步执行耗时逻辑。
            result = async { state.listener.notify(msg).await } => result,
        };
        match result {
            Ok(()) => Json(WebhookReply::ok()).into_response(),
            Err(error) => {
                warn!(%error, "webhook handler failed; requesting redelivery");
                Json(WebhookReply::retry("handler failed")).into_response()
            }
        }
    }
}
