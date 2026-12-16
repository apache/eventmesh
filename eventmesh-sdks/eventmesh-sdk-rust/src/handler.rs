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

//! Request and notification handlers for gRPC streams and TCP connections.

use std::future::Future;

use crate::error::Result;
use crate::message::Message;

/// Handles a delivered EventMesh message.
///
/// Return `Ok(None)` after processing a notification or `Ok(Some(reply))`
/// to answer a synchronous request. Use [`crate::Error::handler`] for application
/// errors. HTTP webhooks use `webhook::NotificationHandler` instead.
/// TCP sends an ACK after success. A gRPC stream sends no separate ACK and a handler
/// error ends the stream. A failed handler does not guarantee redelivery.
///
/// TCP only sends a reply for a request frame. It ignores an unexpected
/// `Some` on other frames and logs a warning. gRPC has no equivalent frame
/// flag. Only return `Some` for requests identified by your application.
/// A subscription's delivery type alone cannot distinguish them.
///
/// Native messages expose received metadata through
/// [`crate::EventMeshMessage::delivery_context`]. Return a newly built business
/// reply; the SDK restores the original request routing automatically.
pub trait MessageHandler: Send + Sync + 'static {
    /// Handle one delivery.
    fn handle(&self, message: Message) -> impl Future<Output = Result<Option<Message>>> + Send;
}

impl<F, Fut> MessageHandler for F
where
    F: Fn(Message) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<Message>>> + Send + 'static,
{
    fn handle(&self, message: Message) -> impl Future<Output = Result<Option<Message>>> + Send {
        (self)(message)
    }
}
