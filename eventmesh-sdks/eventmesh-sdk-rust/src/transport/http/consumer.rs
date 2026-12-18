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

//! 单个 HTTP 消费者角色的订阅注册与心跳生命周期管理。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use tokio::sync::{Mutex, MutexGuard};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::combine_cleanup_results;
use crate::common::status_code::{HttpRetCode, RequestCode};
use crate::config::DEFAULT_HEARTBEAT_INTERVAL;
use crate::error::{Error, Result};
use crate::model::EventMeshProtocolType;
use crate::subscription::{DeliveryMode, Subscription};
use crate::transport::http::client::{HttpClient, RequestFailure};
use crate::transport::http::codec::{self, uri};
use crate::transport::task::BackgroundTask;

type Topics = Arc<HashMap<String, DeliveryMode>>;

#[cfg(feature = "http-server")]
pub(crate) struct CallbackSubscription {
    pub(crate) group: String,
    pub(crate) topics: tokio::sync::watch::Receiver<Topics>,
}

struct Registration {
    client: HttpClient,
    group: String,
    url: String,
    // 首次 SUBSCRIBE 就会把目标节点钉死，即使这次响应丢失也不例外；
    // 退订一整批订阅也不会重置已绑定的节点。
    endpoint: OnceLock<reqwest::Url>,
    // 在每次控制面 POST 及本地状态提交期间（含心跳）持续持有锁。
    // 否则迟到的心跳可能会在成功退订之后又把客户端重新注册回去。
    batch: Mutex<Option<Batch>>,
}

struct Batch {
    topics: Topics,
    state: BatchState,
}

#[derive(PartialEq, Eq)]
enum BatchState {
    Confirmed,
    // 收到明确拒绝后，可对已丢失的注册重新发起订阅。
    NeedsResubscribe,
    // 变更请求正在进行中或结果未明，此时只能执行清理操作。
    Unconfirmed,
}

impl Registration {
    async fn request(
        &self,
        code: i32,
        body: &[(String, String)],
    ) -> std::result::Result<(), RequestFailure> {
        let endpoint = self
            .endpoint
            .get_or_init(|| self.client.select_endpoint().clone());
        let config = self.client.config();
        let headers = codec::build_headers(
            code,
            EventMeshProtocolType::EventMeshMessage,
            codec::NATIVE_PROTOCOL_VERSION,
            config.identity(),
            config.credentials(),
        );
        let path = if code == RequestCode::HEARTBEAT {
            uri::HEARTBEAT
        } else {
            uri::ROOT
        };
        let text = self
            .client
            .post_control(endpoint, path, body, &headers)
            .await?;
        codec::parse_response(&text)
            .and_then(|response| response.ensure_success("HTTP control operation failed"))
            .map_err(|error| match error {
                // 以下错误码均在状态变更前拒绝请求；而 SubscribeProcessor 在更新订阅后
                // 仍可能返回 19，UnSubscribeProcessor 在移除订阅后也可能返回 20。
                Error::Server {
                    code:
                        HttpRetCode::OVERLOAD
                        | HttpRetCode::INVALID_REQUEST_CODE
                        | HttpRetCode::PROTOCOL_HEADER_ERR
                        | HttpRetCode::PROTOCOL_BODY_ERR
                        | HttpRetCode::PROCESSOR_REJECTED
                        | HttpRetCode::ACL_ERR,
                    ..
                } => RequestFailure::Unchanged(error),
                _ => RequestFailure::Unconfirmed(error),
            })
    }
}

/// 绑定单个 HTTP 回调 URL、消费者组和 Runtime 节点的注册句柄。
///
/// 首次心跳在创建 30 秒后触发，之后每隔 30 秒发送一次，且仅对已确认的订阅发送心跳。
/// 相互独立的回调端点应使用各自的注册句柄。如果多个实例共享同一个消费者组，请为各参与者
/// 配置不同的 Runtime 节点，并确保它们的 Topic 与投递模式集合完全一致。
#[must_use = "dropping the registration stops heartbeats without unregistering"]
pub struct WebhookRegistration {
    registration: Arc<Registration>,
    shutdown: CancellationToken,
    heartbeat_handle: Mutex<BackgroundTask<Result<()>>>,
    // 托管回调服务通过 watch 通道检查已订阅 Topic，避免在控制面 POST 期间阻塞加锁。
    #[cfg(feature = "http-server")]
    pub(crate) callback_topics: Option<tokio::sync::watch::Sender<Topics>>,
}

impl WebhookRegistration {
    pub(crate) fn new(
        client: HttpClient,
        group: String,
        url: String,
        lifecycle: CancellationToken,
        runtime: &tokio::runtime::Handle,
    ) -> Result<Self> {
        crate::webhook::validate_webhook_url(&url)?;
        let registration = Arc::new(Registration {
            client,
            group,
            url,
            endpoint: OnceLock::new(),
            batch: Mutex::new(None),
        });
        // 优雅关闭时会先停掉心跳，再停止接收回调请求。
        let shutdown = lifecycle.child_token();
        let heartbeat = spawn_heartbeat(runtime, registration.clone(), shutdown.clone(), lifecycle);
        Ok(Self {
            registration,
            shutdown,
            heartbeat_handle: Mutex::new(BackgroundTask::new(heartbeat)),
            #[cfg(feature = "http-server")]
            callback_topics: None,
        })
    }

    /// 创建该句柄时锁定的回调 URL。
    pub fn webhook_url(&self) -> &str {
        &self.registration.url
    }

    async fn active(&self) -> Result<MutexGuard<'_, Option<Batch>>> {
        let batch = self.registration.batch.lock().await;
        if self.shutdown.is_cancelled() {
            return Err(Error::ChannelClosed("HTTP registration is closed".into()));
        }
        Ok(batch)
    }

    async fn for_subscribe(&self) -> Result<MutexGuard<'_, Option<Batch>>> {
        let batch = self.active().await?;
        if batch
            .as_ref()
            .is_some_and(|b| b.state == BatchState::Unconfirmed)
        {
            return Err(Error::Unsupported(
                "HTTP registration is unconfirmed. Call unsubscribe_all() or close() before registering again".into(),
            ));
        }
        Ok(batch)
    }

    /// 在单次 POST 中注册完整且不重复的异步 Topic 集合。
    ///
    /// 首次合法调用会为当前句柄锁定一个 Runtime 节点，后续重试以及在
    /// [`Self::unsubscribe_all`] 之后的新批次也会继续使用该节点。若在同一节点上重复发起
    /// 第二次订阅，可能导致整个消费者组停止投递。以任意顺序重复提交已确认的相同集合会在本地
    /// 直接返回成功；如需变更订阅集合，必须先成功调用 [`Self::unsubscribe_all`]。
    ///
    /// 调用取消、请求超时或 Runtime 返回如 19 这类错误时，订阅可能已经在服务端生效。
    /// 处于未确认状态的批次会暂停心跳，并阻止再次注册，直到调用 [`Self::unsubscribe_all`]
    /// 或 [`Self::close`]。
    pub async fn subscribe_all(
        &self,
        subscriptions: impl IntoIterator<Item = Subscription>,
    ) -> Result<()> {
        let items: Vec<_> = subscriptions.into_iter().collect();
        crate::webhook::validate_webhook_subscriptions(&items)?;
        let mut topics = HashMap::with_capacity(items.len());
        for item in &items {
            if topics
                .insert(item.topic.clone(), item.delivery_mode)
                .is_some()
            {
                return Err(Error::InvalidArgument(format!(
                    "duplicate topic {:?} in HTTP registration",
                    item.topic,
                )));
            }
        }

        let mut slot = self.for_subscribe().await?;
        if let Some(batch) = slot.as_ref() {
            if batch.state == BatchState::NeedsResubscribe {
                return Err(Error::Unsupported(
                    "HTTP registration was lost. Retry resubscribe() or call close()".into(),
                ));
            }
            if *batch.topics == topics {
                return Ok(());
            }
            return Err(Error::Unsupported(
                "cannot change an active HTTP registration. Call unsubscribe_all() first".into(),
            ));
        }
        self.submit(&mut slot, Arc::new(topics), &items).await
    }

    /// 在确认注册已丢失（例如 Runtime 重启）后，重新提交完整的订阅批次。
    /// 仅靠心跳无法恢复丢失的注册；但注意不要对正常生效中的注册盲目重放，否则可能导致
    /// 整个消费者组停止投递。
    ///
    /// 若本次重放收到明确拒绝，可以继续重试；若结果未确认，则需调用
    /// [`Self::unsubscribe_all`] 或 [`Self::close`] 完成清理。
    pub async fn resubscribe(&self) -> Result<()> {
        let mut slot = self.for_subscribe().await?;
        let batch = slot.as_mut().ok_or_else(not_registered)?;
        // 即使后续编码重放请求失败，调用方也已确认原注册丢失，因此先切换状态。
        batch.state = BatchState::NeedsResubscribe;
        let topics = batch.topics.clone();
        let items: Vec<_> = topics
            .iter()
            .map(|(topic, &mode)| Subscription::new(topic).with_delivery_mode(mode))
            .collect();
        self.submit(&mut slot, topics, &items).await
    }

    async fn submit(
        &self,
        slot: &mut Option<Batch>,
        topics: Topics,
        items: &[Subscription],
    ) -> Result<()> {
        let registration = &self.registration;
        let body = codec::encode_subscribe(items, &registration.url, &registration.group)?;
        // 只有重放流程在遇到明确拒绝时才需要保留原有批次。
        let replay = slot.is_some();
        // 在让出执行权之前先记录订阅意图：即便调用方稍后取消该 Future，
        // Runtime 也可能在 POST 返回之前就已经开始推送回调。
        #[cfg(feature = "http-server")]
        if let (false, Some(callback)) = (replay, &self.callback_topics) {
            callback.send_replace(topics.clone());
        }
        let batch = slot.insert(Batch {
            topics,
            state: BatchState::Unconfirmed,
        });
        match registration.request(RequestCode::SUBSCRIBE, &body).await {
            Ok(()) => {
                batch.state = BatchState::Confirmed;
                Ok(())
            }
            Err(RequestFailure::Unchanged(error)) => {
                if replay {
                    batch.state = BatchState::NeedsResubscribe;
                } else {
                    self.clear_batch(slot);
                }
                Err(error)
            }
            Err(RequestFailure::Unconfirmed(error)) => Err(error),
        }
    }

    /// 通知心跳任务停止，但不会向远端发起退订。
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// 等待心跳任务退出并上报任务中的错误。
    ///
    /// 瞬时传输异常和服务端过载会在下一个周期自动重试；遇到永久性拒绝（例如 ACL 鉴权失败）
    /// 时，心跳任务会终止并返回底层错误。如需向远端退订当前批次，请调用 [`Self::close`]。
    ///
    /// 只有第一个完成的 `join()`（包括 [`Self::close`] 内部发起的那次）会拿到任务结果；
    /// 其他并发或后续的 `join()` 调用即便在心跳失败的情况下也会返回 `Ok(())`。
    /// 取消本次等待不会丢失任务所有权和待取结果——再次调用 `join()` 即可继续等待，或者
    /// 直接 drop 该注册句柄以中止后台任务。
    pub async fn join(&self) -> Result<()> {
        let mut task = self.heartbeat_handle.lock().await;
        task.wait().await;
        match task.take_result() {
            Some(Ok(result)) => result,
            Some(Err(error)) => Err(Error::ChannelClosed(format!(
                "HTTP heartbeat task failed: {error}"
            ))),
            None => Ok(()),
        }
    }

    /// 在原先绑定的 Runtime 节点上移除全部订阅 Topic。
    /// 由于仅移除单个 Topic 可能导致整个消费者组被摘除，本 SDK 不会提交部分退订请求。
    ///
    /// 退订成功后句柄仍保持打开，可继续注册新批次。若结果未确认，心跳将被暂停，
    /// 请重试退订或调用 [`Self::close`] 完成清理。
    pub async fn unsubscribe_all(&self) -> Result<()> {
        let mut slot = self.active().await?;
        self.unregister(&mut slot).await
    }

    /// 等待已发出的心跳结束、停止后续调度、向远端退订并等待心跳任务退出。
    ///
    /// 清理范围包含未确认状态的批次；如果退订失败，可以再次调用 `close()` 重试。
    /// 注意：即使退订成功，延迟到达的旧注册请求仍有可能在其后生效。
    ///
    /// 本方法内部会调用 [`Self::join`] 并上报尚未消费的心跳错误。若等待被取消，任务结果
    /// 仍会保留；而在某次 `join()` 已经完成后，再次调用 `close()` 只会返回本次清理的结果。
    pub async fn close(&self) -> Result<()> {
        let unregister_result = self.stop_and_unregister().await;
        let join_result = self.join().await;
        combine_cleanup_results(unregister_result, join_result)
    }

    pub(crate) async fn stop_and_unregister(&self) -> Result<()> {
        let mut slot = self.registration.batch.lock().await;
        self.shutdown();
        if slot.is_none() {
            return Ok(());
        }
        self.unregister(&mut slot).await
    }

    async fn unregister(&self, slot: &mut Option<Batch>) -> Result<()> {
        let batch = slot.as_mut().ok_or_else(not_registered)?;
        let registration = &self.registration;
        let topics: Vec<_> = batch.topics.keys().map(String::as_str).collect();
        let body = codec::encode_unsubscribe(&topics, &registration.url, &registration.group)?;
        let previous = std::mem::replace(&mut batch.state, BatchState::Unconfirmed);
        match registration.request(RequestCode::UNSUBSCRIBE, &body).await {
            Ok(()) => {
                self.clear_batch(slot);
                Ok(())
            }
            Err(RequestFailure::Unchanged(error)) => {
                batch.state = previous;
                Err(error)
            }
            Err(RequestFailure::Unconfirmed(error)) => Err(error),
        }
    }

    fn clear_batch(&self, slot: &mut Option<Batch>) {
        *slot = None;
        #[cfg(feature = "http-server")]
        if let Some(callback) = &self.callback_topics {
            callback.send_replace(Topics::default());
        }
    }
}

fn not_registered() -> Error {
    Error::InvalidArgument("webhook URL is not registered".into())
}

impl Drop for WebhookRegistration {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn retryable_heartbeat(error: &Error) -> bool {
    match error {
        Error::Timeout(_) | Error::HttpTransport(_) | Error::Io(_) => true,
        Error::Http { status, source, .. } => {
            matches!(status, 408 | 425 | 429 | 500..=599) || (*status < 300 && source.is_some())
        }
        Error::Server {
            code:
                HttpRetCode::OVERLOAD
                | HttpRetCode::STOP
                | HttpRetCode::PROCESSOR_REJECTED
                | HttpRetCode::RUNTIME_ERR
                | HttpRetCode::HEARTBEAT_ERR
                | HttpRetCode::SEND_OVER_LIMIT,
            ..
        } => true,
        _ => false,
    }
}

fn spawn_heartbeat(
    runtime: &tokio::runtime::Handle,
    registration: Arc<Registration>,
    shutdown: CancellationToken,
    lifecycle: CancellationToken,
) -> JoinHandle<Result<()>> {
    // 心跳遇到致命错误或 panic 时必须唤醒正在等待 axum 退出的托管消费者；
    // 而正常关闭流程会继续维持回调服务，直到退订完成。
    let stop_on_failure = lifecycle.drop_guard();
    let first = tokio::time::Instant::now() + DEFAULT_HEARTBEAT_INTERVAL;
    runtime.spawn(async move {
        // 即使上一次 POST 耗时较长，也保持与 Java SDK 一致的固定周期节拍。
        let mut interval = tokio::time::interval_at(first, DEFAULT_HEARTBEAT_INTERVAL);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = shutdown.cancelled() => break,
            }
            let state = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                state = registration.batch.lock() => state,
            };
            if shutdown.is_cancelled() {
                break;
            }
            let Some(batch) = state.as_ref().filter(|b| b.state == BatchState::Confirmed) else {
                continue;
            };
            let body = codec::encode_heartbeat(
                batch.topics.keys().map(String::as_str),
                &registration.url,
                &registration.group,
            )?;
            let result = registration
                .request(RequestCode::HEARTBEAT, &body)
                .await
                .map_err(RequestFailure::into_error);
            match result {
                Ok(()) => debug!(count = batch.topics.len(), "HTTP heartbeat ok"),
                Err(error) if retryable_heartbeat(&error) => {
                    warn!(%error, "HTTP heartbeat failed, retrying on next tick")
                }
                Err(error) => return Err(error),
            }
        }
        stop_on_failure.disarm();
        Ok(())
    })
}

#[cfg(test)]
mod tests;
