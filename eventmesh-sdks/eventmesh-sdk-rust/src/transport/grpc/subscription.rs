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

use std::collections::{BTreeMap, HashSet};
use std::future::Future;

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

// One stream, or one batch per webhook URL. Mode and delivery type are
// immutable while a topic is active. Runtime matches removal by mode as well.
struct Batch {
    target: Target,
    topics: BTreeMap<String, Subscription>,
}

impl Batch {
    fn new(target: Target, items: Vec<Subscription>) -> Self {
        Self {
            target,
            topics: items
                .into_iter()
                .map(|item| (item.topic.clone(), item))
                .collect(),
        }
    }

    fn items(&self) -> Vec<Subscription> {
        self.topics.values().cloned().collect()
    }
}

pub(super) struct Subscriptions {
    client: ChannelClient,
    pub(super) config: GrpcConfig,
    options: ConsumerOptions,
    pub(super) shutdown: CancellationToken,
    // Every RPC or enqueue, its local commit, and heartbeat replay run under
    // this lock. A stale heartbeat cannot resurrect a confirmed removal.
    batches: Mutex<Vec<Batch>>,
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
            config,
            options,
            shutdown: CancellationToken::new(),
            batches: Mutex::new(Vec::new()),
        }
    }

    pub(super) async fn open_stream(
        &mut self,
        items: Vec<Subscription>,
    ) -> Result<(mpsc::Sender<PbCloudEvent>, tonic::Streaming<PbCloudEvent>)> {
        validate_batch(&items)?;
        let event = self.event(None, &items)?;
        let (sender, stream) = self.client.subscribe_stream(event).await?;
        self.batches
            .get_mut()
            .push(Batch::new(Target::Stream(sender.downgrade()), items));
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
                let response = self.timed(self.client.subscribe_webhook(event)).await?;
                codec::to_response(&response).ensure_success("subscribe failed")
            }
            Target::Stream(sender) => {
                let closed = || Error::ChannelClosed("gRPC stream is not active".into());
                let tx = sender.upgrade().ok_or_else(closed)?;
                tokio::select! {
                    biased;
                    _ = self.shutdown.cancelled() => Err(closed()),
                    permit = self.timed(async { tx.reserve().await.map_err(|_| closed()) }) => {
                        permit?.send(event);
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
                if old != item {
                    return Err(Error::Unsupported(format!(
                        "cannot change the mode or delivery type for active gRPC topic {:?}",
                        item.topic
                    )));
                }
            }
        }

        if let Some(batch) = batches
            .iter_mut()
            .find(|batch| batch.target.url() == url.as_deref())
        {
            self.submit(&batch.target, &items).await?;
            batch
                .topics
                .extend(items.into_iter().map(|item| (item.topic.clone(), item)));
        } else {
            let target = Target::Webhook(
                url.ok_or_else(|| Error::ChannelClosed("gRPC stream is not active".into()))?,
            );
            self.submit(&target, &items).await?;
            batches.push(Batch::new(target, items));
        }
        Ok(())
    }

    async fn unregister(&self, url: Option<&str>, items: &[Subscription]) -> Result<()> {
        let event = self.event(url, items)?;
        let response = self.timed(self.client.unsubscribe(event)).await?;
        codec::to_response(&response).ensure_success("unsubscribe failed")
    }

    pub(super) async fn end_stream(&self, requested: Option<Subscription>) -> Result<()> {
        let mut batches = self.active().await?;
        let stream = batches
            .first()
            .ok_or_else(|| Error::ChannelClosed("gRPC stream is not active".into()))?;
        if let Some(item) = requested {
            if stream.topics.get(&item.topic) != Some(&item) {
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
        self.unregister(None, &stream.items()).await?;
        batches.clear();
        self.shutdown.cancel();
        Ok(())
    }

    pub(super) async fn unsubscribe_webhook(
        &self,
        items: Vec<Subscription>,
        url: String,
    ) -> Result<()> {
        validate_batch(&items)?;
        crate::webhook::validate_webhook_url(&url)?;
        let mut batches = self.active().await?;
        for batch in &*batches {
            for item in &items {
                if batch
                    .topics
                    .get(&item.topic)
                    .is_some_and(|old| old != item || batch.target.url() != Some(url.as_str()))
                {
                    return Err(Error::InvalidArgument(format!(
                        "subscription {item} does not match the registered webhook"
                    )));
                }
            }
        }
        // Allow explicit cleanup even if a previous subscribe timed out before
        // confirmation. Only confirmed removals change the local records.
        self.unregister(Some(&url), &items).await?;
        if let Some(batch) = batches
            .iter_mut()
            .find(|batch| batch.target.url() == Some(&url))
        {
            for item in items {
                batch.topics.remove(&item.topic);
            }
            batches.retain(|batch| !batch.topics.is_empty());
        }
        Ok(())
    }

    pub(super) async fn close_webhooks(&self) -> Result<()> {
        // Drain a submitted heartbeat before stopping scheduling. Cleanup also
        // works after shutdown or a terminal heartbeat failure.
        let mut batches = self.batches.lock().await;
        self.shutdown.cancel();
        let mut first_error = None;
        for index in (0..batches.len()).rev() {
            let batch = &batches[index];
            match self.unregister(batch.target.url(), &batch.items()).await {
                Ok(()) => {
                    batches.swap_remove(index);
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    pub(super) async fn heartbeat(&self) -> Result<()> {
        let batches = self.batches.lock().await;
        if batches.is_empty() || self.shutdown.is_cancelled() {
            return Ok(());
        }
        let items: Vec<_> = batches
            .iter()
            .flat_map(|batch| {
                batch.topics.keys().map(|topic| {
                    // The codec converts an absent webhook URL into the wire
                    // placeholder used for stream subscriptions.
                    (
                        topic.clone(),
                        batch.target.url().unwrap_or_default().to_owned(),
                    )
                })
            })
            .collect();
        let event = codec::build_heartbeat(&self.config, self.options.group(), &items)?;
        let response = self.timed(self.client.heartbeat(event)).await?;
        let response = codec::to_response(&response);
        if response.code != Some(i64::from(StatusCode::CLIENT_RESUBSCRIBE)) {
            return response.ensure_success("heartbeat failed");
        }
        for batch in &*batches {
            self.submit(&batch.target, &batch.items()).await?;
        }
        Ok(())
    }
}
