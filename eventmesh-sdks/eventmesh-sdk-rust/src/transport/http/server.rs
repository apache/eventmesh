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

//! 内置 Webhook 服务端（基于 axum）。
//!
//! 接收 EventMesh Runtime 推送的消息并分发给 [`NotificationHandler`]。对外推荐的
//! [`crate::http::HttpClient::consumer`] 会统一管理该服务端及其订阅生命周期；如果应用
//! 需要更细粒度的控制，也可以单独绑定 [`crate::webhook::WebhookServer`]。托管生命周期的
//! 完整用法参见 `examples/http/consumer_server.rs`。

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use axum::{
    extract::DefaultBodyLimit,
    routing::{post, MethodRouter},
    Router,
};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::error::{Error, Result};
use crate::transport::http::consumer::CallbackSubscription;
use crate::transport::http::webhook::{WebhookHandler, WebhookState};
use crate::webhook::{NotificationHandler, WebhookOptions};

/// 基于 axum 构建的内置 Webhook 服务端。
///
/// 先通过 [`WebhookServer::bind`] 完成端口绑定，按需调用
/// [`WebhookServer::with_graceful_shutdown`] 配置优雅停机信号，最后 `.await` 启动服务。
///
/// 直接丢弃（drop）正在运行的服务 Future 会向处理中的回调发出取消信号，并阻止已有连接上
/// 继续分发新请求；在连接允许的情况下，被中断的回调会向 Runtime 请求重投。如果希望等待
/// 正在执行的处理器自然结束，请触发优雅停机信号并继续 `.await` 该服务端。
///
/// 服务端监听在 `addr` 上，但向 EventMesh Runtime 注册的 URL（由 [`WebhookServer::url`]
/// 返回）必须能*从 Runtime 所在网络视角*访问到。例如 Runtime 跑在 Docker 容器里、而消费者
/// 跑在宿主机上时，`0.0.0.0` 无法作为有效回调地址，此时应通过
/// [`WebhookServer::with_advertise_url`] 指定 Runtime 实际能 POST 到的 URL。
///
/// # 订阅失败后保留注册句柄
///
/// 请将 [`WebhookRegistration`](crate::http::WebhookRegistration) 保留在订阅 Future
/// 之外。这样即使订阅请求失败或被取消，依然可以用同一个句柄去原先选定的节点上执行退订。
///
/// 请为每次注册分配独立的回调 URL。独立运行的服务端只会把解码后的 [`Message`](crate::Message)
/// 交给处理器，对于 CloudEvents 而言，此时无法访问外层表单里的 Topic 和投递组（事件内部
/// 携带的组名可能来自更早一次投递）。如需自动校验，请使用
/// [`HttpClient::consumer`](crate::http::HttpClient::consumer)；如需自行校验表单，
/// 请自建端点并在转换消息前检查 [`parse_push_body`](crate::http::codec::parse_push_body)
/// 返回的字段。
///
/// ```no_run
/// use std::future::{Future, IntoFuture};
/// use std::net::SocketAddr;
/// use eventmesh::{
///     combine_cleanup_results, webhook::WebhookServer, HttpClient,
///     NotificationHandler, Result, Subscription,
/// };
///
/// async fn serve(
///     client: &HttpClient,
///     addr: SocketAddr,
///     handler: impl NotificationHandler,
///     stop: impl Future<Output = ()>,
/// ) -> Result<()> {
///     let (shutdown, stopped) = tokio::sync::oneshot::channel();
///     let server = WebhookServer::bind(addr, handler).await?
///         .with_graceful_shutdown(async { let _ = stopped.await; });
///     let registration = client.webhook_registration("orders-worker", server.url())?;
///     let mut serving = server.into_future();
///     let result = tokio::select! {
///         result = &mut serving => {
///             return combine_cleanup_results(result, registration.close().await);
///         }
///         _ = stop => Ok(()),
///         result = async {
///             registration.subscribe_all([Subscription::new("orders")]).await?;
///             registration.join().await
///         } => result,
///     };
///     let unregister = async {
///         let cleanup = registration.close().await;
///         // 趁当前还持有消费者组归属权，可在此重试失败的退订操作。
///         let _ = shutdown.send(());
///         combine_cleanup_results(result, cleanup)
///     };
///     let (result, drained) = tokio::join!(unregister, serving);
///     combine_cleanup_results(result, drained)
/// }
/// ```
#[must_use = "the bound webhook server must be awaited to serve callbacks"]
pub struct WebhookServer {
    callback: MethodRouter,
    abort_handlers: CancellationToken,
    addr: SocketAddr,
    listener: tokio::net::TcpListener,
    options: WebhookOptions,
    shutdown: Option<Pin<Box<dyn Future<Output = ()> + Send + 'static>>>,
}

impl WebhookServer {
    /// 在返回前即完成 `addr` 的端口绑定，避免调用方注册 Webhook URL 后出现连接被拒的空窗期。
    ///
    /// Webhook 只支持确认投递，因此无法绑定会返回业务回复内容的处理器。
    ///
    /// ```compile_fail
    /// use eventmesh::{webhook::WebhookServer, Message};
    ///
    /// # async fn bind(addr: std::net::SocketAddr) {
    /// let _ = WebhookServer::bind(addr, |message: Message| async move {
    ///     Ok(Some(message))
    /// }).await;
    /// # }
    /// ```
    pub async fn bind<H>(addr: SocketAddr, handler: H) -> Result<Self>
    where
        H: NotificationHandler,
    {
        Self::bind_with_abort(
            WebhookOptions::new(addr),
            handler,
            CancellationToken::new(),
            None,
        )
        .await
    }

    pub(crate) async fn bind_with_abort<H>(
        options: WebhookOptions,
        handler: H,
        abort_handlers: CancellationToken,
        subscription: Option<CallbackSubscription>,
    ) -> Result<Self>
    where
        H: NotificationHandler,
    {
        let listener = tokio::net::TcpListener::bind(options.bind_addr()).await?;
        let addr = listener.local_addr()?;
        let callback = post(WebhookHandler::handle).with_state(Arc::new(WebhookState::new(
            handler,
            abort_handlers.clone(),
            subscription,
        )));
        Ok(Self {
            callback,
            abort_handlers,
            addr,
            listener,
            options,
            shutdown: None,
        })
    }

    /// 返回应向 EventMesh Runtime 注册的完整 Webhook URL。
    ///
    /// 如果设置了 [`with_advertise_url`](Self::with_advertise_url) 则直接返回该值；
    /// 否则根据实际绑定的地址推导出 `http://{addr}{path}`。注意，当绑定到 `0.0.0.0` 时，
    /// 推导出的地址无法从其他主机或 Docker 容器访问，这类场景请务必使用 `with_advertise_url`。
    pub fn url(&self) -> String {
        self.options.url(self.addr)
    }

    /// 覆盖 [`url`](Self::url) 返回的对外通告 Webhook URL。
    ///
    /// 当本地监听地址无法从 EventMesh Runtime 侧访问时（如绑定到 `0.0.0.0` 或 Runtime
    /// 运行在 Docker 容器内）可使用此方法，例如 `http://127.0.0.1:9090/eventmesh/callback`。
    /// 除非另行调用了 [`Self::with_local_path`]，否则通告 URL 中的路径也会同时用作本地路由。
    pub fn with_advertise_url(mut self, url: impl Into<String>) -> Self {
        self.options = self.options.with_advertise_url(url);
        self
    }

    /// 当反向代理改写了对外通告路径时，显式指定本地监听的字面路由路径。
    /// 若路径不合法，服务端 Future 执行时会返回配置错误。
    pub fn with_local_path(mut self, path: impl Into<String>) -> Self {
        self.options = self.options.with_local_path(path);
        self
    }

    /// 限制完整 form-urlencoded 回调请求体的最大字节数（默认 2 MiB）。
    /// 超出限制的请求在进入处理器之前就会直接返回 HTTP 413。若使用托管消费者，
    /// 请通过 [`crate::webhook::WebhookOptions::with_max_body_bytes`] 配置。
    pub fn with_max_body_bytes(mut self, bytes: usize) -> Self {
        self.options = self.options.with_max_body_bytes(bytes);
        self
    }

    /// 绑定优雅停机信号。当 `signal` 完成时，服务端停止接收新连接并排空当前活跃连接
    /// （包括正在读取请求体的连接）。服务端本身不设排空超时上限。
    pub fn with_graceful_shutdown(
        mut self,
        signal: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        self.shutdown = Some(Box::pin(signal));
        self
    }

    /// 监听并服务经 `WebhookOptions` 校验后的字面路径。
    pub(crate) async fn serve(self, path: &str) -> Result<()> {
        info!("webhook server listening on http://{}", self.addr);
        let router = Router::new()
            .route(path, self.callback)
            .layer(DefaultBodyLimit::max(self.options.max_body_bytes));
        // axum 会在独立的连接任务中派发回调；在整个优雅排空期间保持 guard 存活，
        // 确保只有在被取消时才会中断正在执行的处理器。
        let _abort = self.abort_handlers.drop_guard();
        let serve = axum::serve(self.listener, router);
        let result = if let Some(signal) = self.shutdown {
            // axum 同样会为停机信号单独 spawn 任务；即使应用层信号永远不触发，
            // 也通过 oneshot 将该任务的生命周期绑定到当前监听服务上。
            let (_serving, dropped) = tokio::sync::oneshot::channel::<()>();
            serve
                .with_graceful_shutdown(async move {
                    tokio::select! {
                        () = signal => {}
                        _ = dropped => {}
                    }
                })
                .await
        } else {
            serve.await
        };
        result.map_err(|e| Error::Protocol {
            transport: "http",
            message: format!("webhook server error: {e}"),
        })
    }
}

impl IntoFuture for WebhookServer {
    type Output = Result<()>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<()>> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            // 独立构建模式下，调用方在绑定端口后仍可能继续修改路由路径。
            let path = self.options.route()?;
            self.serve(&path).await
        })
    }
}

#[cfg(test)]
mod tests;
