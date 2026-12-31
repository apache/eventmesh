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

//! 供显式订阅操作与心跳重放共同使用的 gRPC 订阅控制模块。

use std::collections::{btree_map::Entry, BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex as SyncMutex};

use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;

use super::{codec, heartbeat, GrpcChannel};
use crate::common::status_code::StatusCode;
use crate::error::{Error, Result};
use crate::proto_gen::PbCloudEvent;
use crate::subscription::Subscription;

// Runtime 在同一消费者组和 Topic 下按 IP + PID 索引流式推送端；
// 同一个通道的所有克隆对外上报的客户端身份完全相同，跨消费模式也一样会冲突。
type TopicOwners = HashMap<String, Arc<()>>;

pub(super) type StreamRegistry = Arc<SyncMutex<HashMap<String, TopicOwners>>>;

struct StreamLease {
    registry: StreamRegistry,
    group: String,
    id: Arc<()>,
}

impl StreamLease {
    fn claim(&self, items: &[Subscription]) -> Result<()> {
        let mut streams = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let topics = streams.entry(self.group.clone()).or_default();
        // 先校验整批 Topic，确认没有冲突后再统一占坑；
        // 同一个持有者重放自己的订阅时无需重复复制 Topic 名称。
        for item in items {
            if topics
                .get(&item.topic)
                .is_some_and(|other| !Arc::ptr_eq(&self.id, other))
            {
                return Err(Error::Unsupported(format!(
                    "another stream on this gRPC channel already owns group {:?}, topic {:?}",
                    self.group, item.topic
                )));
            }
        }
        for item in items {
            if !topics.contains_key(&item.topic) {
                topics.insert(item.topic.clone(), self.id.clone());
            }
        }
        Ok(())
    }
}

impl Drop for StreamLease {
    fn drop(&mut self) {
        let mut streams = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(topics) = streams.get_mut(&self.group) {
            topics.retain(|_, current| !Arc::ptr_eq(&self.id, current));
            if topics.is_empty() {
                streams.remove(&self.group);
            }
        }
    }
}

fn rejected_by_validation(error: &Error) -> bool {
    matches!(
        error,
        Error::Server {
            code: StatusCode::PROTOCOL_HEADER_ERR | StatusCode::PROTOCOL_BODY_ERR,
            ..
        }
    )
}

fn rejected_before_registration(error: &Error) -> bool {
    rejected_by_validation(error)
        || matches!(
            error,
            Error::Server {
                code: StatusCode::ACL_ERR,
                ..
            }
        )
}

fn validate_batch(items: &[Subscription]) -> Result<()> {
    if items.is_empty() {
        return Err(Error::InvalidArgument(
            "subscription items must not be empty".into(),
        ));
    }
    for item in items {
        item.validate()?;
    }
    validate_distinct_topics(items)
}

fn validate_distinct_topics(items: &[Subscription]) -> Result<()> {
    let mut topics = HashSet::with_capacity(items.len());
    for item in items {
        if !topics.insert(&item.topic) {
            return Err(Error::InvalidArgument(format!(
                "duplicate topic {:?} in gRPC subscription",
                item.topic
            )));
        }
    }
    Ok(())
}

// 每种角色在发 RPC 或入队直至本地状态提交的整个区间内，都持有自己的状态锁；
// 心跳重放与显式变更共用同一把锁，避免并发交错。
pub(super) struct Control {
    pub(super) channel: GrpcChannel,
    group: String,
    pub(super) shutdown: CancellationToken,
}

impl Control {
    fn new(channel: GrpcChannel, group: String) -> Self {
        Self {
            channel,
            group,
            shutdown: CancellationToken::new(),
        }
    }

    fn ensure_active(&self) -> Result<()> {
        if self.shutdown.is_cancelled() {
            return Err(Error::ChannelClosed("gRPC consumer is shut down".into()));
        }
        Ok(())
    }

    fn event(&self, url: Option<&str>, items: &[Subscription]) -> Result<PbCloudEvent> {
        codec::build_subscription_event(&self.channel.config, &self.group, url, items)
    }

    async fn timed<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        let timeout = self.channel.config.request_timeout();
        tokio::time::timeout(timeout, operation)
            .await
            .map_err(|_| Error::Timeout(timeout))?
    }

    async fn unregister(&self, url: Option<&str>, items: &[Subscription]) -> Result<()> {
        let event = self.event(url, items)?;
        let response = self.timed(self.channel.unsubscribe(event)).await?;
        codec::to_response(&response).ensure_success("unsubscribe failed")
    }

    fn heartbeat_event<'a>(
        &self,
        items: impl Iterator<Item = (&'a str, Option<&'a str>)>,
    ) -> Result<Option<PbCloudEvent>> {
        codec::build_heartbeat(&self.channel.config, &self.group, items)
    }

    async fn needs_replay(&self, event: Option<PbCloudEvent>) -> Result<bool> {
        let Some(event) = event else {
            return Ok(false);
        };
        if self.shutdown.is_cancelled() {
            return Ok(false);
        }
        let response = self.timed(self.channel.heartbeat(event)).await?;
        let response = codec::to_response(&response);
        if response.code == Some(i64::from(StatusCode::CLIENT_RESUBSCRIBE)) {
            return Ok(true);
        }
        response.ensure_success("heartbeat failed")?;
        Ok(false)
    }
}

struct ActiveStream {
    // 真正的 sender 由流驱动任务独占持有；订阅记录只拿弱引用，
    // 绝不能在本地停机时把出站请求流死死拖住不放。
    sender: mpsc::WeakSender<PbCloudEvent>,
    items: Vec<Subscription>,
}

pub(super) struct StreamSubscriptions {
    pub(super) control: Control,
    // Drop 时可以直接摘掉租约，无需等待在途的异步操作。
    lease: SyncMutex<Option<Arc<StreamLease>>>,
    stream: Mutex<Option<ActiveStream>>,
}

fn stream_closed() -> Error {
    Error::ChannelClosed("gRPC stream is not active".into())
}

impl StreamSubscriptions {
    pub(super) fn new(channel: GrpcChannel, group: &str) -> Self {
        Self {
            control: Control::new(channel, group.to_owned()),
            lease: SyncMutex::new(None),
            stream: Mutex::new(None),
        }
    }

    fn stream_lease(&self) -> Result<Arc<StreamLease>> {
        self.lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(stream_closed)
    }

    pub(super) fn stop_stream(&self) {
        self.control.shutdown.cancel();
        let _lease = self.lease.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    pub(super) async fn open_stream(
        &mut self,
        items: Vec<Subscription>,
    ) -> Result<(mpsc::Sender<PbCloudEvent>, tonic::Streaming<PbCloudEvent>)> {
        validate_batch(&items)?;
        let event = self.control.event(None, &items)?;
        let lease = StreamLease {
            registry: self.control.channel.streams.clone(),
            group: self.control.group.clone(),
            id: Arc::new(()),
        };
        lease.claim(&items)?;
        let (sender, stream) = self.control.channel.subscribe_stream(event).await?;
        *self.lease.get_mut().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(lease));
        *self.stream.get_mut() = Some(ActiveStream {
            sender: sender.downgrade(),
            items,
        });
        Ok((sender, stream))
    }

    async fn enqueue(&self, stream: &ActiveStream, items: &[Subscription]) -> Result<()> {
        let event = self.control.event(None, items)?;
        let tx = stream.sender.upgrade().ok_or_else(stream_closed)?;
        tokio::select! {
            biased;
            _ = self.control.shutdown.cancelled() => Err(stream_closed()),
            permit = self.control.timed(async { tx.reserve().await.map_err(|_| stream_closed()) }) => {
                let permit = permit?;
                // 占下新 Topic 租约和真正入队之间不能有任何 await，
                // 保证被取消或超时的入队操作绝不会残留占坑 key。
                let lease = self.stream_lease()?;
                lease.claim(items)?;
                permit.send(event);
                Ok(())
            }
        }
    }

    pub(super) async fn subscribe(&self, item: Subscription) -> Result<()> {
        item.validate()?;
        let mut active = self.stream.lock().await;
        self.control.ensure_active()?;
        let stream = active.as_mut().ok_or_else(stream_closed)?;
        let existing = stream.items.iter().find(|old| old.topic == item.topic);
        if existing.is_some_and(|old| old != &item) {
            return Err(mode_change(&item));
        }
        self.enqueue(stream, std::slice::from_ref(&item)).await?;
        if existing.is_none() {
            stream.items.push(item);
        }
        Ok(())
    }

    pub(super) async fn end_stream(&self) -> Result<()> {
        let mut active = self.stream.lock().await;
        self.control.ensure_active()?;
        let stream = active.as_ref().ok_or_else(stream_closed)?;
        // 即使驱动任务比本次退订 RPC 更早结束，也要先攥住租约，
        // 防止在退订还没返回前就有新流顶进来被这次退订误伤。
        let _lease = self.stream_lease()?;
        self.control.unregister(None, &stream.items).await?;
        *active = None;
        self.stop_stream();
        Ok(())
    }

    // Runtime 可能在响应一元退订 RPC 之前就先把流断掉了；
    // 只有成功执行的 `end_stream` 才会把 active stream 置空。
    // 这里加上超时上限，避免调用方不再 poll 退订 RPC 时一直卡住。
    pub(super) async fn check_stream_eof(&self) -> Result<()> {
        if tokio::time::timeout(
            self.control.channel.config.request_timeout(),
            self.stream.lock(),
        )
        .await
        .is_ok_and(|active| active.is_none())
        {
            return Ok(());
        }
        Err(Error::ChannelClosed(
            "Runtime ended the gRPC subscription stream unexpectedly".into(),
        ))
    }

    pub(super) async fn heartbeat(&self) -> Result<()> {
        let active = self.stream.lock().await;
        let Some(stream) = active.as_ref() else {
            return Ok(());
        };
        let items = stream.items.iter().map(|item| (item.topic.as_str(), None));
        let request = self.control.heartbeat_event(items)?;
        if self.control.needs_replay(request).await? {
            self.enqueue(stream, &stream.items).await?;
        }
        Ok(())
    }
}

fn mode_change(item: &Subscription) -> Error {
    Error::Unsupported(format!(
        "cannot change the mode or delivery type for tracked gRPC topic {:?}",
        item.topic
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    // 已收到 Webhook 注册成功响应确认。
    Active,
    // 首次 Webhook 注册请求可能已经送达 Runtime；
    // 只能通过对这条完全一致的订阅执行显式操作来收敛状态。
    Unconfirmed,
    // 消费者组重启失败或退订结果不确定，重新注册前必须先清理；
    // `close()` 只会自动注销其中 `confirmed == true` 的 Topic。
    CleanupRequired { confirmed: bool },
}

impl State {
    fn was_confirmed(self) -> bool {
        matches!(
            self,
            Self::Active | Self::CleanupRequired { confirmed: true }
        )
    }
}

struct Registration {
    item: Subscription,
    state: State,
}

// 同一 URL 的一次 RPC 里可能混有新增 Topic 和已有 Topic，
// 失败时批次内各个 Topic 的最终状态可能各不相同。
#[derive(Default)]
struct WebhookBatch {
    topics: BTreeMap<String, Registration>,
}

impl WebhookBatch {
    fn activate(&mut self, items: Vec<Subscription>) {
        for item in items {
            self.topics.insert(
                item.topic.clone(),
                Registration {
                    item,
                    state: State::Active,
                },
            );
        }
    }

    fn active(&self) -> impl Iterator<Item = &Subscription> {
        self.topics
            .values()
            .filter(|r| r.state == State::Active)
            .map(|r| &r.item)
    }

    // 在 await RPC 之前先占坑；即使 future 中途被 drop，新 Topic 也会留在待确认状态，
    // 不会惊动已确认或此前状态未定的旧 Topic。
    fn reserve_new<'a>(&mut self, items: &'a [Subscription]) -> Vec<&'a str> {
        let mut added = Vec::new();
        for item in items {
            if let Entry::Vacant(slot) = self.topics.entry(item.topic.clone()) {
                slot.insert(Registration {
                    item: item.clone(),
                    state: State::Unconfirmed,
                });
                added.push(item.topic.as_str());
            }
        }
        added
    }
}

pub(super) struct WebhookSubscriptions {
    pub(super) control: Control,
    batches: Mutex<BTreeMap<String, WebhookBatch>>,
}

impl WebhookSubscriptions {
    pub(super) fn new(channel: GrpcChannel, group: String) -> Self {
        Self {
            control: Control::new(channel, group),
            batches: Mutex::new(BTreeMap::new()),
        }
    }

    async fn submit(&self, url: &str, items: &[Subscription]) -> Result<()> {
        let event = self.control.event(Some(url), items)?;
        let response = self
            .control
            .timed(self.control.channel.subscribe_webhook(event))
            .await?;
        codec::to_response(&response).ensure_success("subscribe failed")
    }

    pub(super) async fn subscribe(&self, items: Vec<Subscription>, url: String) -> Result<()> {
        crate::webhook::validate_webhook_subscriptions(&items)?;
        crate::webhook::validate_webhook_url(&url)?;
        validate_distinct_topics(&items)?;
        let mut batches = self.batches.lock().await;
        self.control.ensure_active()?;
        for (registered_url, batch) in &*batches {
            for item in &items {
                let Some(old) = batch.topics.get(&item.topic) else {
                    continue;
                };
                // 对同一个客户端和 Topic，Runtime 只会刷新最先注册的那个 URL。
                if registered_url != &url {
                    return Err(Error::Unsupported(format!(
                        "gRPC topic {:?} already has a webhook URL. Use a separate consumer group for another callback",
                        item.topic
                    )));
                }
                if &old.item != item {
                    return Err(mode_change(item));
                }
                if matches!(old.state, State::CleanupRequired { .. }) {
                    return Err(Error::Unsupported(format!(
                        "unsubscribe gRPC topic {:?} with its original parameters before registering it again",
                        item.topic
                    )));
                }
            }
        }

        let batch = batches.entry(url.clone()).or_default();
        let added = batch.reserve_new(&items);
        if let Err(error) = self.submit(&url, &items).await {
            match error {
                Error::Server {
                    code: StatusCode::SUBSCRIBE_ERR,
                    ..
                } => {
                    // 同步覆盖此前未确认 Topic 的重试；同批次里原本已确认的 Topic
                    // 保持原有的心跳与清理策略不变。
                    for item in items {
                        if let Some(registration) = batch.topics.get_mut(&item.topic) {
                            if registration.state == State::Unconfirmed {
                                registration.state = State::CleanupRequired { confirmed: false };
                            }
                        }
                    }
                }
                // 这类拒绝发生在 Runtime 修改注册表之前，可以放心回滚本次占位。
                _ if rejected_before_registration(&error) => {
                    for topic in added {
                        batch.topics.remove(topic);
                    }
                    if batch.topics.is_empty() {
                        batches.remove(&url);
                    }
                }
                _ => {}
            }
            return Err(error);
        }
        batch.activate(items);
        Ok(())
    }

    pub(super) async fn unsubscribe(&self, items: Vec<Subscription>, url: String) -> Result<()> {
        validate_batch(&items)?;
        let mut batches = self.batches.lock().await;
        let stopped = self.control.shutdown.is_cancelled();
        let closed = || Error::ChannelClosed("gRPC consumer is shut down".into());
        let batch = batches.get_mut(&url).ok_or_else(|| {
            if stopped {
                closed()
            } else {
                Error::InvalidArgument("webhook URL is not registered by this consumer".into())
            }
        })?;
        // Runtime 1.12 在退订时可能会把同 Topic、同模式的其他客户端心跳记录一起清掉，
        // 因此绝不能为本地未跟踪的注册发退订请求。
        for item in &items {
            let old = batch.topics.get(&item.topic);
            if stopped && old.is_none_or(|r| r.state.was_confirmed()) {
                return Err(closed());
            }
            if old.map(|r| &r.item) != Some(item) {
                return Err(Error::InvalidArgument(format!(
                    "subscription {item} does not match the registered webhook"
                )));
            }
        }
        let mut previous = Vec::new();
        for item in &items {
            if let Some(registration) = batch
                .topics
                .get_mut(&item.topic)
                .filter(|r| !matches!(r.state, State::CleanupRequired { .. }))
            {
                previous.push((&item.topic, registration.state));
                registration.state = State::CleanupRequired {
                    confirmed: registration.state.was_confirmed(),
                };
            }
        }
        if let Err(error) = self.control.unregister(Some(&url), &items).await {
            // `UnsubscribeProcessor` 会先校验 header 和 body，校验不通过不会删任何东西；
            // 不过更早之前的退订尝试仍有可能已经生效。
            if rejected_by_validation(&error) {
                for (topic, state) in previous {
                    if let Some(registration) = batch.topics.get_mut(topic) {
                        registration.state = state;
                    }
                }
            }
            return Err(error);
        }
        for item in items {
            batch.topics.remove(&item.topic);
        }
        if batch.topics.is_empty() {
            batches.remove(&url);
        }
        Ok(())
    }

    pub(super) async fn close(&self) -> Result<()> {
        // 先等已经提交的心跳跑完，再停止后续调度；
        // 即使此前已经调用过 `shutdown()` 或心跳遇到了致命错误，这里的清理照样可用。
        let mut batches = self.batches.lock().await;
        self.control.shutdown.cancel();
        let mut first_error = None;
        let mut topics = Vec::new();
        for (url, batch) in &mut *batches {
            let mut remove = Vec::new();
            for registration in batch.topics.values() {
                if registration.state.was_confirmed() {
                    remove.push(registration.item.clone());
                } else {
                    topics.push(registration.item.topic.clone());
                }
            }
            if remove.is_empty() {
                continue;
            }
            match self.control.unregister(Some(url), &remove).await {
                Ok(()) => {
                    batch.topics.retain(|_, r| !r.state.was_confirmed());
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        batches.retain(|_, batch| !batch.topics.is_empty());
        if let Some(error) = first_error {
            return Err(error);
        }
        if !topics.is_empty() {
            topics.sort_unstable();
            return Err(Error::UnconfirmedSubscriptions { topics });
        }
        Ok(())
    }

    pub(super) async fn heartbeat(&self) -> Result<()> {
        let batches = self.batches.lock().await;
        let items = batches.iter().flat_map(|(url, batch)| {
            batch
                .active()
                .map(move |item| (item.topic.as_str(), Some(url.as_str())))
        });
        let request = self.control.heartbeat_event(items)?;
        if self.control.needs_replay(request).await? {
            tracing::warn!(
                group = self.control.group,
                code = StatusCode::CLIENT_RESUBSCRIBE,
                "Runtime requested gRPC webhook replay. If this persists, verify the group, callback URL and client identity"
            );
            // 每次重放都按相同顺序遍历各 URL；单个 URL 遇到临时故障时，
            // 不能饿死排在后面的其他注册。
            let mut first_error = None;
            for (url, batch) in &*batches {
                let active: Vec<_> = batch.active().cloned().collect();
                if active.is_empty() {
                    continue;
                }
                match self.submit(url, &active).await {
                    Ok(()) => {}
                    Err(error) if heartbeat::retryable(&error) => {
                        first_error.get_or_insert(error);
                    }
                    Err(error) => return Err(error),
                }
            }
            if let Some(error) = first_error {
                return Err(error);
            }
        }
        Ok(())
    }
}
