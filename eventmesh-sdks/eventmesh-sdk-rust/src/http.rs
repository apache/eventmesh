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

//! HTTP 客户端 API（对应 `http-client` Feature，也包含在 `http` 中）。
//!
//! 生产者、外部 Webhook 注册以及编解码辅助函数都不绑定特定 Web 框架；
//! 启用 `http-server` 后会额外提供由 SDK 托管的 axum 消费者。

/// 与具体 Web 框架无关的辅助工具，用于搭建自定义 Webhook 回调端点。
pub mod codec {
    pub use crate::transport::http::codec::{
        parse_push_body, PushMessageRequestBody, WebhookReply,
    };
}

#[cfg(feature = "http-server")]
use crate::combine_cleanup_results;
use crate::error::{Error, Result};
#[cfg(feature = "http-server")]
use crate::subscription::Subscription;
#[cfg(feature = "http-server")]
use crate::transport::http::{consumer::CallbackSubscription, WebhookServer};
pub use crate::transport::http::{HttpClient, HttpProducer, WebhookRegistration};
#[cfg(feature = "http-server")]
use crate::transport::task::BackgroundTask;
#[cfg(feature = "http-server")]
use crate::webhook::{NotificationHandler, WebhookOptions};
#[cfg(feature = "http-server")]
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

fn prepare_consumer(group: &str) -> Result<tokio::runtime::Handle> {
    crate::config::validate_group("consumer", group)?;
    tokio::runtime::Handle::try_current().map_err(|_| {
        Error::Config("HTTP consumer construction requires an active Tokio runtime".into())
    })
}

impl HttpClient {
    /// 为指定生产者组创建一个发布角色句柄。
    pub fn producer(&self, group: impl Into<String>) -> Result<HttpProducer> {
        HttpProducer::new(self.clone(), group.into())
    }

    /// 启动一个由 SDK 托管的 HTTP 消费者。
    ///
    /// 方法会先绑定本地回调端口，再向服务端注册订阅。返回的消费者句柄把内置 axum 服务、
    /// 一份 Runtime 订阅注册以及后台心跳任务作为一个整体生命周期来管理。
    /// 此接口需要启用 `http-server` Feature（也包含在 `http` 中）。
    /// 回调可传入 [`NotificationHandler`] 或返回 `Result<()>` 的异步闭包；返回错误时会要求
    /// Runtime 重新投递，因为 Webhook 通道不支持发送业务回复。
    ///
    /// 请把该消费组需要订阅的所有 Topic 一次性注册：同一个 Runtime 节点如果对同一消费组收到
    /// 第二次注册请求，可能会导致该组停止接收消息。每个句柄应使用独立的消费组。
    /// 托管服务在注册进行期间就会开始接受目标 Topic 的投递；遇到非目标 Topic，或者表单中
    /// `extFields.rsp0group` 指向其他消费组时，会直接要求重投而不进入业务回调（若回调未携带
    /// `rsp0group`，仍会按 Topic 白名单过滤）。
    ///
    /// 如果启动阶段的订阅注册失败，SDK 会取消挂起的回调并在连接仍可用时返回重投响应；
    /// 若注册在服务端可能已经生效，还会尝试自动注销后再返回。如果清理过程也失败，会通过
    /// [`Error::Cleanup`] 一并上报且不返回消费者句柄。若你希望自行掌控清理与重试策略，
    /// 请单独绑定 [`WebhookServer`](crate::webhook::WebhookServer) 并持有
    /// [`Self::webhook_registration`] 返回的注册句柄。
    /// 启动失败后的清理会等待当前活跃连接（包括仍在读取请求体的连接）结束，且 SDK 不对该等待设超时。
    /// 取消本次启动 Future 只会停止本地任务，已被 Runtime 受理的注册不会因取消而自动回滚。
    #[cfg(feature = "http-server")]
    pub async fn consumer<H>(
        &self,
        group: impl Into<String>,
        webhook: WebhookOptions,
        subscriptions: impl IntoIterator<Item = Subscription>,
        handler: H,
    ) -> Result<HttpConsumer>
    where
        H: NotificationHandler,
    {
        let path = webhook.managed_route()?;
        let group = group.into();
        let runtime = prepare_consumer(&group)?;
        let subscriptions: Vec<_> = subscriptions.into_iter().collect();
        let lifecycle = CancellationToken::new();
        // 先绑定端口以确定临时端口（ephemeral port），再敲定最终回调 URL。
        let (topics, receiver) = tokio::sync::watch::channel(Default::default());
        let abort_handlers = CancellationToken::new();
        let server = WebhookServer::bind_with_abort(
            webhook,
            handler,
            abort_handlers.clone(),
            Some(CallbackSubscription {
                group: group.clone(),
                topics: receiver,
            }),
        )
        .await?;
        let mut registration = WebhookRegistration::new(
            self.clone(),
            group,
            server.url(),
            lifecycle.clone(),
            &runtime,
        )?;
        registration.callback_topics = Some(topics);
        let server = server.with_graceful_shutdown(lifecycle.clone().cancelled_owned());

        // 无论服务任务以何种方式退出（正常结束、panic 或被取消），都确保同步停止心跳任务。
        let stop_on_exit = lifecycle.clone().drop_guard();
        let server_handle = runtime.spawn(async move {
            let _guard = stop_on_exit;
            server.serve(&path).await
        });
        // 在下一个 await 之前就把任务所有权交由 consumer 托管，
        // 这样即使启动中途 Future 被取消，也会触发与完整消费者一致的 Drop 清理逻辑。
        let consumer = HttpConsumer {
            registration,
            lifecycle,
            abort_handlers,
            server_handle: Mutex::new(BackgroundTask::new(server_handle)),
        };

        if let Err(error) = consumer.subscribe_all(subscriptions).await {
            // 提前到达的回调可能依赖调用方完成启动初始化；
            // 在 close 等待服务排空前先取消这些回调，避免死锁或卡住。
            consumer.abort_handlers.cancel();
            return combine_cleanup_results(Err(error), consumer.close().await);
        }

        let server_finished = consumer.server_handle.lock().await.is_finished();
        if server_finished {
            consumer.close().await?;
            return Err(Error::ChannelClosed(
                "HTTP webhook server stopped during consumer startup".into(),
            ));
        }

        Ok(consumer)
    }

    /// 管理一个由业务方自行托管的 HTTP(S) 回调注册。请传入 Runtime 可达的绝对 URL，
    /// 非法 URL 会返回 [`crate::Error::InvalidArgument`]。
    ///
    /// 首次调用 [`WebhookRegistration::subscribe_all`] 时会选定一个 Runtime 节点，并在该句柄的
    /// 整个生命周期内固定使用它。如需显式指定节点，可构造只包含单个 [`crate::config::Endpoint`]
    /// 的客户端；消息发布仍会继续走客户端的负载均衡策略。
    pub fn webhook_registration(
        &self,
        group: impl Into<String>,
        webhook_url: impl Into<String>,
    ) -> Result<WebhookRegistration> {
        let group = group.into();
        let runtime = prepare_consumer(&group)?;
        WebhookRegistration::new(
            self.clone(),
            group,
            webhook_url.into(),
            CancellationToken::new(),
            &runtime,
        )
    }
}

/// 由 SDK 托管、内置 axum 回调服务的 HTTP 消费者。
///
/// 调用 [`Self::close`] 会平滑排空正在执行的回调；直接 drop 消费者则会取消挂起的回调 Future，
/// 并在连接仍可用时返回重投响应，但无法撤销已经产生的副作用或终止被 detach 出去的后台任务。
#[cfg(feature = "http-server")]
#[must_use = "dropping the consumer stops the callback server and heartbeats without unregistering"]
pub struct HttpConsumer {
    registration: WebhookRegistration,
    lifecycle: CancellationToken,
    abort_handlers: CancellationToken,
    server_handle: Mutex<BackgroundTask<Result<()>>>,
}

#[cfg(feature = "http-server")]
impl HttpConsumer {
    /// 在运行中的回调服务上注册一整批 Topic 订阅。
    ///
    /// 初始订阅已由 [`HttpClient::consumer`] 完成注册。重复提交与当前已确认集合完全一致的批次
    /// 会在本地直接成功；若 Topic 集合或模式有变化，则在 [`Self::unsubscribe_all`] 成功之前会返回
    /// [`Error::Unsupported`]。先退订再重新订阅是两个独立操作，中间可能产生消息投递空窗。
    /// 若只是服务端丢失了注册状态需要恢复，请调用 [`Self::resubscribe`]。
    pub async fn subscribe_all(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
    ) -> Result<()> {
        self.registration.subscribe_all(subscriptions).await
    }

    /// 在不重启回调服务的前提下，向原 Runtime 节点重新恢复全部已记录的 Topic 订阅。
    /// 请仅在确认 Runtime 已丢失注册状态后调用；对健康注册重复发起订阅可能导致该消费组停止收消息。
    /// 重试与清理行为详见 [`WebhookRegistration::resubscribe`]。
    pub async fn resubscribe(&self) -> Result<()> {
        self.registration.resubscribe().await
    }

    /// 退订全部 Topic，同时保持本地回调服务继续运行。
    ///
    /// 退订成功后，后续晚到的投递会直接要求服务端重试，不再进入业务回调（已在执行中的回调仍可跑完）。
    /// 之后可再次调用 [`Self::subscribe_all`] 注册新的批次。若当前没有任何已注册批次，
    /// 会返回 [`Error::InvalidArgument`]。如需连同回调服务一并停止，请使用 [`Self::close`]。
    pub async fn unsubscribe_all(&self) -> Result<()> {
        self.registration.unsubscribe_all().await
    }

    /// 返回已向 EventMesh 注册的回调 URL。
    pub fn webhook_url(&self) -> &str {
        self.registration.webhook_url()
    }

    /// 发出停止信号，通知心跳任务和本地回调服务退出。
    pub fn shutdown(&self) {
        self.lifecycle.cancel();
    }

    /// 等待回调服务退出，并上报后台任务的执行结果。
    ///
    /// 如果心跳遭遇永久性拒绝，回调服务也会随之停止，原始错误会在这里返回；
    /// 如需同时向服务端注销订阅，请调用 [`Self::close`]。
    ///
    /// 只有第一个完成的 `join()`（包括 [`Self::close`] 内部发起的那次）会拿到后台任务的真实结果；
    /// 其他并发或后续调用即使之前发生过错误，也都会返回 `Ok(())`。
    /// 取消等待不会丢失任务所有权或尚未取出的结果：再次调用 `join()` 可继续等待，
    /// 直接 drop 消费者则会中止后台任务。
    pub async fn join(&self) -> Result<()> {
        let mut server = self.server_handle.lock().await;
        server.wait().await;
        let heartbeat_result = self.registration.join().await;
        let server_result = match server.take_result() {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(server_join_error(error)),
            None => Ok(()),
        };
        combine_cleanup_results(server_result, heartbeat_result)
    }

    /// 排空在途心跳、停止后续心跳调度、向服务端注销订阅并回收后台任务。
    ///
    /// 一旦开始关闭，后续的订阅变更请求都会被拒绝。如果远端注销失败，失败状态仍会保留，
    /// 之后再次调用 `close` 可以继续重试注销。
    ///
    /// 该方法内部会调用 [`Self::join`]，并一并上报尚未被取走的服务或心跳错误。
    /// 取消等待不会丢失任务结果；在 `join` 已完成后再次调用 `close()`，则只返回本次清理尝试的结果。
    pub async fn close(&self) -> Result<()> {
        let unregister_result = self.registration.stop_and_unregister().await;
        self.shutdown();
        let join_result = self.join().await;
        combine_cleanup_results(unregister_result, join_result)
    }
}

#[cfg(feature = "http-server")]
impl Drop for HttpConsumer {
    fn drop(&mut self) {
        // axum 会为每个连接单独 spawn 任务；只中止 listener 无法停掉在途回调，
        // 必须同时取消 abort_handlers，避免所有者销毁后回调仍在后台跑。
        self.abort_handlers.cancel();
        self.shutdown();
    }
}

#[cfg(feature = "http-server")]
fn server_join_error(error: tokio::task::JoinError) -> Error {
    Error::Protocol {
        transport: "http",
        message: format!("webhook server task failed: {error}"),
    }
}

#[cfg(all(test, feature = "http-server"))]
mod tests;
