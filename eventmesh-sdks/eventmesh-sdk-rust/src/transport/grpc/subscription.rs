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

//! gRPC subscription control shared by explicit operations and heartbeat replay.

use std::collections::{btree_map::Entry, BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as SyncMutex};

use tokio::sync::{mpsc, Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;

use super::{codec, ChannelClient};
use crate::common::status_code::StatusCode;
use crate::config::{ConsumerOptions, GrpcConfig};
use crate::error::{Error, Result};
use crate::grpc::GrpcChannel;
use crate::model::EventMeshProtocolType;
use crate::proto_gen::PbCloudEvent;
use crate::subscription::Subscription;

// Runtime indexes stream emitters by IP and PID within a group and topic.
// All clones of a channel advertise the same identity, even across modes.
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
        // Check the whole batch before reserving anything. The same owner
        // can replay its subscriptions without copying the topic names.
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

enum Target {
    // The stream driver owns the sender. Keeping a subscription record after
    // teardown must never hold the outbound stream open.
    Stream(mpsc::WeakSender<PbCloudEvent>),
    Webhook(String),
}

impl Target {
    fn url(&self) -> Option<&str> {
        match self {
            Self::Stream(_) => None,
            Self::Webhook(url) => Some(url),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    // Queued on the stream or confirmed by a webhook response.
    Active,
    // The first webhook registration may have reached Runtime. Only an
    // explicit operation on this exact subscription can resolve it.
    Unconfirmed,
    // Runtime may have recorded the topic before a failed broker restart.
    // Retrying the same registration can succeed without restarting it.
    NeedsUnsubscribe,
    // A late removal could undo a new registration. Block all registration
    // attempts and remember whether close may retry cleanup automatically.
    Removing { confirmed: bool },
}

impl State {
    fn was_confirmed(self) -> bool {
        matches!(self, Self::Active | Self::Removing { confirmed: true })
    }
}

struct Registration {
    item: Subscription,
    state: State,
}

// One stream, or one batch per webhook URL. A single RPC can include both
// existing and new topics, so the registration state belongs to each topic.
struct Batch {
    target: Target,
    topics: BTreeMap<String, Registration>,
    // A webhook replay was acknowledged, but no heartbeat has confirmed
    // that Runtime recognizes this identity for the same registrations.
    webhook_replayed: bool,
}

impl Batch {
    fn new(target: Target) -> Self {
        Self {
            target,
            topics: BTreeMap::new(),
            webhook_replayed: false,
        }
    }

    fn activate(&mut self, items: Vec<Subscription>) {
        self.webhook_replayed = false;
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

    // Reserve before awaiting the RPC. Dropping the future leaves the new
    // topics reserved without disturbing confirmed or earlier uncertain ones.
    fn reserve_new<'a>(&mut self, items: &'a [Subscription]) -> Vec<&'a str> {
        let mut added = Vec::new();
        if matches!(self.target, Target::Webhook(_)) {
            for item in items {
                if let Entry::Vacant(slot) = self.topics.entry(item.topic.clone()) {
                    slot.insert(Registration {
                        item: item.clone(),
                        state: State::Unconfirmed,
                    });
                    added.push(item.topic.as_str());
                }
            }
        }
        added
    }
}

pub(super) struct Subscriptions {
    client: ChannelClient,
    // A synchronous lock lets Drop detach the lease without waiting for an
    // in-flight control operation. Only the Arc is cloned under this lock.
    stream_lease: SyncMutex<Option<Arc<StreamLease>>>,
    pub(super) config: GrpcConfig,
    options: ConsumerOptions,
    pub(super) shutdown: CancellationToken,
    // Every RPC or enqueue, its local commit, and heartbeat replay run under
    // this lock. A stale heartbeat cannot resurrect a confirmed removal.
    batches: Mutex<Vec<Batch>>,
    // A successful control RPC cannot establish that a group restart worked.
    delivery_needs_verification: AtomicBool,
}

// Runtime can change the registry, then fail to restart the entire group.
// Track this separately from the per-topic cleanup state. Dropping an RPC
// future after submission leaves the same uncertainty as a lost response.
struct PendingWebhookChange<'a> {
    subscriptions: &'a Subscriptions,
    resolved: bool,
}

impl Drop for PendingWebhookChange<'_> {
    fn drop(&mut self) {
        let flag = &self.subscriptions.delivery_needs_verification;
        if !self.resolved && !flag.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                group = self.subscriptions.options.group(),
                "gRPC webhook change may have interrupted the entire consumer group. \
                 Verify delivery on every topic, including previously confirmed topics"
            );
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
    let mut topics = HashSet::with_capacity(items.len());
    for item in items {
        item.validate()?;
        if !topics.insert(&item.topic) {
            return Err(Error::InvalidArgument(format!(
                "duplicate topic {:?} in gRPC subscription",
                item.topic
            )));
        }
    }
    Ok(())
}

impl Subscriptions {
    pub(super) fn new(channel: GrpcChannel, options: ConsumerOptions) -> Self {
        let (client, config) = channel.into_parts();
        Self {
            client,
            stream_lease: SyncMutex::new(None),
            config,
            options,
            shutdown: CancellationToken::new(),
            batches: Mutex::new(Vec::new()),
            delivery_needs_verification: AtomicBool::new(false),
        }
    }

    pub(super) fn delivery_needs_verification(&self) -> bool {
        self.delivery_needs_verification.load(Ordering::Relaxed)
    }

    fn stream_lease(&self) -> Result<Arc<StreamLease>> {
        self.stream_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| Error::ChannelClosed("gRPC stream is not active".into()))
    }

    pub(super) fn stop_stream(&self) {
        self.shutdown.cancel();
        let _lease = self
            .stream_lease
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    pub(super) async fn open_stream(
        &mut self,
        items: Vec<Subscription>,
    ) -> Result<(mpsc::Sender<PbCloudEvent>, tonic::Streaming<PbCloudEvent>)> {
        validate_batch(&items)?;
        let event = self.event(None, &items)?;
        let lease = StreamLease {
            registry: self.client.streams.clone(),
            group: self.options.group().to_owned(),
            id: Arc::new(()),
        };
        lease.claim(&items)?;
        let (sender, stream) = self.client.subscribe_stream(event).await?;
        *self
            .stream_lease
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(lease));
        let mut batch = Batch::new(Target::Stream(sender.downgrade()));
        batch.activate(items);
        self.batches.get_mut().push(batch);
        Ok((sender, stream))
    }

    async fn active(&self) -> Result<MutexGuard<'_, Vec<Batch>>> {
        let batches = self.batches.lock().await;
        if self.shutdown.is_cancelled() {
            return Err(Error::ChannelClosed("gRPC consumer is shut down".into()));
        }
        Ok(batches)
    }

    fn event(&self, url: Option<&str>, items: &[Subscription]) -> Result<PbCloudEvent> {
        codec::build_subscription_event(
            &self.config,
            self.options.group(),
            EventMeshProtocolType::EventMeshMessage,
            url,
            items,
        )
    }

    async fn timed<T>(&self, operation: impl Future<Output = Result<T>>) -> Result<T> {
        let timeout = self.config.request_timeout();
        tokio::time::timeout(timeout, operation)
            .await
            .map_err(|_| Error::Timeout(timeout))?
    }

    // Both explicit registration and replay require a checked response for a
    // webhook. Stream acceptance is asynchronous and checked by the driver.
    async fn submit(&self, target: &Target, items: &[Subscription]) -> Result<()> {
        let event = self.event(target.url(), items)?;
        match target {
            Target::Webhook(_) => {
                let mut change = PendingWebhookChange {
                    subscriptions: self,
                    resolved: false,
                };
                let response = self.timed(self.client.subscribe_webhook(event)).await?;
                let result = codec::to_response(&response).ensure_success("subscribe failed");
                change.resolved =
                    result.is_ok() || result.as_ref().is_err_and(rejected_before_registration);
                result
            }
            Target::Stream(sender) => {
                let closed = || Error::ChannelClosed("gRPC stream is not active".into());
                let tx = sender.upgrade().ok_or_else(closed)?;
                tokio::select! {
                    biased;
                    _ = self.shutdown.cancelled() => Err(closed()),
                    permit = self.timed(async { tx.reserve().await.map_err(|_| closed()) }) => {
                        let permit = permit?;
                        // No await between claiming a new topic and enqueueing
                        // it. A cancelled or timed-out enqueue takes no keys.
                        let lease = self.stream_lease()?;
                        lease.claim(items)?;
                        permit.send(event);
                        Ok(())
                    }
                }
            }
        }
    }

    pub(super) async fn subscribe(
        &self,
        items: Vec<Subscription>,
        url: Option<String>,
    ) -> Result<()> {
        if let Some(url) = &url {
            crate::webhook::validate_registration(&items, url)?;
        }
        validate_batch(&items)?;
        let mut batches = self.active().await?;
        for batch in &*batches {
            for item in &items {
                let Some(old) = batch.topics.get(&item.topic) else {
                    continue;
                };
                // The Runtime refreshes only the first URL for a client and topic.
                if batch.target.url() != url.as_deref() {
                    return Err(Error::Unsupported(format!(
                        "gRPC topic {:?} already has a webhook URL. Use a separate consumer group for another callback",
                        item.topic
                    )));
                }
                if &old.item != item {
                    return Err(Error::Unsupported(format!(
                        "cannot change the mode or delivery type for tracked gRPC topic {:?}",
                        item.topic
                    )));
                }
                if matches!(old.state, State::NeedsUnsubscribe | State::Removing { .. }) {
                    return Err(Error::Unsupported(format!(
                        "unsubscribe gRPC topic {:?} with its original parameters before registering it again",
                        item.topic
                    )));
                }
            }
        }

        let index = match batches
            .iter()
            .position(|batch| batch.target.url() == url.as_deref())
        {
            Some(index) => index,
            None => {
                let url =
                    url.ok_or_else(|| Error::ChannelClosed("gRPC stream is not active".into()))?;
                batches.push(Batch::new(Target::Webhook(url)));
                batches.len() - 1
            }
        };
        let batch = &mut batches[index];
        let added = batch.reserve_new(&items);
        if let Err(error) = self.submit(&batch.target, &items).await {
            match error {
                Error::Server {
                    code: StatusCode::SUBSCRIBE_ERR,
                    ..
                } => {
                    // Include retries of previously uncertain topics. A
                    // confirmed sibling keeps its heartbeat and cleanup policy.
                    for item in items {
                        if let Some(registration) = batch.topics.get_mut(&item.topic) {
                            if registration.state == State::Unconfirmed {
                                registration.state = State::NeedsUnsubscribe;
                            }
                        }
                    }
                }
                // These rejections precede any change to the registry.
                _ if rejected_before_registration(&error) => {
                    for topic in added {
                        batch.topics.remove(topic);
                    }
                    if batch.topics.is_empty() {
                        batches.swap_remove(index);
                    }
                }
                _ => {}
            }
            return Err(error);
        }
        batch.activate(items);
        Ok(())
    }

    async fn unregister(&self, url: Option<&str>, items: &[Subscription]) -> Result<()> {
        let event = self.event(url, items)?;
        let mut change = url.map(|_| PendingWebhookChange {
            subscriptions: self,
            resolved: false,
        });
        let response = self.timed(self.client.unsubscribe(event)).await?;
        let result = codec::to_response(&response).ensure_success("unsubscribe failed");
        if let Some(change) = &mut change {
            change.resolved = result.is_ok() || result.as_ref().is_err_and(rejected_by_validation);
        }
        result
    }

    pub(super) async fn end_stream(&self, requested: Option<Subscription>) -> Result<()> {
        let mut batches = self.active().await?;
        let stream = batches
            .first()
            .ok_or_else(|| Error::ChannelClosed("gRPC stream is not active".into()))?;
        if let Some(item) = requested {
            if stream.topics.get(&item.topic).map(|r| &r.item) != Some(&item) {
                return Err(Error::InvalidArgument(format!(
                    "subscription {item} is not on this stream"
                )));
            }
            if stream.topics.len() > 1 {
                return Err(Error::Unsupported(
                    "partial unsubscribe closes the entire gRPC stream; use unsubscribe_all() or separate consumers".into(),
                ));
            }
        }
        let items: Vec<_> = stream.active().cloned().collect();
        // A concurrent shutdown may finish the driver before this RPC
        // returns. Keep a replacement out of reach of the old removal.
        let _lease = self.stream_lease()?;
        self.unregister(None, &items).await?;
        batches.clear();
        self.stop_stream();
        Ok(())
    }

    // Runtime can finish the stream before acknowledging the unary unsubscribe.
    // After the driver stops new operations, only a successful end_stream can
    // empty the batch. Bound this wait even if the caller stops polling the RPC.
    pub(super) async fn check_stream_eof(&self) -> Result<()> {
        if tokio::time::timeout(self.config.request_timeout(), self.batches.lock())
            .await
            .is_ok_and(|batches| batches.is_empty())
        {
            return Ok(());
        }
        Err(Error::ChannelClosed(
            "Runtime ended the gRPC subscription stream unexpectedly".into(),
        ))
    }

    pub(super) async fn unsubscribe_webhook(
        &self,
        items: Vec<Subscription>,
        url: String,
    ) -> Result<()> {
        validate_batch(&items)?;
        crate::webhook::validate_webhook_url(&url)?;
        let mut batches = self.batches.lock().await;
        let stopped = self.shutdown.is_cancelled();
        let closed = || Error::ChannelClosed("gRPC consumer is shut down".into());
        let batch = batches
            .iter_mut()
            .find(|batch| batch.target.url() == Some(&url))
            .ok_or_else(|| {
                if stopped {
                    closed()
                } else {
                    Error::InvalidArgument("webhook URL is not registered by this consumer".into())
                }
            })?;
        // Runtime 1.12 can remove other clients' heartbeat records for this
        // topic and mode. Never submit a removal for an untracked registration.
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
                .filter(|r| !matches!(r.state, State::Removing { .. }))
            {
                previous.push((&item.topic, registration.state));
                registration.state = State::Removing {
                    confirmed: registration.state.was_confirmed(),
                };
            }
        }
        if let Err(error) = self.unregister(Some(&url), &items).await {
            // UnsubscribeProcessor validates the header and body before
            // removing anything. Earlier attempts may still have taken effect.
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
        batch.webhook_replayed = false;
        batches.retain(|batch| !batch.topics.is_empty());
        Ok(())
    }

    pub(super) async fn close_webhooks(&self) -> Result<()> {
        // Drain a submitted heartbeat before stopping scheduling. Cleanup also
        // works after shutdown or a terminal heartbeat failure.
        let mut batches = self.batches.lock().await;
        self.shutdown.cancel();
        let mut first_error = None;
        let mut topics = Vec::new();
        for index in (0..batches.len()).rev() {
            let batch = &mut batches[index];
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
            match self.unregister(batch.target.url(), &remove).await {
                Ok(()) => {
                    batch.topics.retain(|_, r| !r.state.was_confirmed());
                    if batch.topics.is_empty() {
                        batches.swap_remove(index);
                    }
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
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
        let mut batches = self.batches.lock().await;
        if batches.is_empty() || self.shutdown.is_cancelled() {
            return Ok(());
        }
        let items: Vec<_> = batches
            .iter()
            .flat_map(|batch| {
                batch.active().map(|item| {
                    // The codec converts an absent webhook URL into the wire
                    // placeholder used for stream subscriptions.
                    (
                        item.topic.clone(),
                        batch.target.url().unwrap_or_default().to_owned(),
                    )
                })
            })
            .collect();
        if items.is_empty() {
            return Ok(());
        }
        let event = codec::build_heartbeat(&self.config, self.options.group(), &items)?;
        let replayed = batches
            .iter()
            .all(|batch| batch.webhook_replayed || batch.active().next().is_none());
        // Only consecutive status 30 responses count. A transport failure
        // between them can indicate another Runtime restart.
        for batch in &mut *batches {
            batch.webhook_replayed = false;
        }
        let response = self.timed(self.client.heartbeat(event)).await?;
        let response = codec::to_response(&response);
        if response.code != Some(i64::from(StatusCode::CLIENT_RESUBSCRIBE)) {
            return response.ensure_success("heartbeat failed");
        }
        // Runtime may refresh the old entry for a URL after a client restart
        // without updating its identity. Another replay would keep that entry
        // alive indefinitely while the current client fails every heartbeat.
        if replayed {
            self.delivery_needs_verification
                .store(true, Ordering::Relaxed);
            let message = "Runtime requested webhook replay again after a successful replay. \
                           Verify the group, callback URL, and client identity";
            tracing::warn!(group = self.options.group(), "{message}");
            return response.ensure_success(message);
        }
        for batch in &mut *batches {
            let active: Vec<_> = batch.active().cloned().collect();
            if !active.is_empty() {
                self.submit(&batch.target, &active).await?;
                batch.webhook_replayed = matches!(batch.target, Target::Webhook(_));
            }
        }
        Ok(())
    }
}
