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

//! Internal webhook handler used by the built-in [`WebhookServer`].
//!
//! This module is **not** part of the public API. It wires the push-body codec
//! ([`crate::transport::http::codec::parse_push_body`]) together with a
//! [`NotificationHandler`] into an axum handler consumed exclusively by
//! [`WebhookServer`](crate::transport::http::server::WebhookServer).
//!
//! Users who want to host their own HTTP endpoint (with axum, actix, plain
//! hyper, or any other framework) should ignore this module and build on the
//! public codec utilities directly — see the `consumer_custom` example and the
//! [`codec`](crate::transport::http::codec) module docs.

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

/// Shared state for the webhook handler, holding the message listener.
pub(crate) struct WebhookState<L: NotificationHandler> {
    listener: L,
    abort_handlers: CancellationToken,
    subscription: Option<CallbackSubscription>,
}

impl<L: NotificationHandler> WebhookState<L> {
    /// Create state wrapping the given listener.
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
            // Standalone servers have no registration to check.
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

/// Internal axum handler used by [`WebhookServer`](crate::transport::http::server::WebhookServer).
///
/// Not part of the public API. To receive pushes on your own server, implement
/// a handler with the public [`codec`](crate::transport::http::codec) helpers
/// instead (see the `consumer_custom` example).
pub(crate) struct WebhookHandler;

impl WebhookHandler {
    /// The actual handler function. Extracts the body bytes, parses the
    /// form-urlencoded push body, dispatches to the listener, and returns the
    /// JSON acknowledgment `{"retCode": <int>}`.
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
            // Defer construction too, as a handler can do work before
            // returning its future.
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
