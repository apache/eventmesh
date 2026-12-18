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

//! 基于已连接 tonic [`Channel`] 的底层 gRPC 客户端封装。

use std::sync::Arc;
use std::time::Duration;

use tonic::codegen::tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Streaming};

use super::subscription::StreamRegistry;
use crate::config::GrpcConfig;
use crate::error::{Error, Result};
use crate::proto_gen::{
    ConsumerServiceClient, HeartbeatServiceClient, PbCloudEvent, PbCloudEventBatch,
    PublisherServiceClient,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

// `grpc-timeout` 最多只允许 8 位数字，且最大时间单位是小时；
// 如果超出可编码范围，tonic 的 `Request::set_timeout` 会直接 panic。
fn validate_deadline(timeout: Duration) -> std::result::Result<(), String> {
    if timeout.as_secs() / 3600 > 99_999_999 {
        return Err("gRPC request timeout must be less than 100000000 hours".into());
    }
    Ok(())
}

fn unary_request<T>(payload: T, timeout: Duration) -> Result<Request<T>> {
    validate_deadline(timeout).map_err(Error::InvalidArgument)?;
    let mut request = Request::new(payload);
    request.set_timeout(timeout);
    Ok(request)
}

/// 已建立连接的 EventMesh gRPC 通道。
///
/// 请在将要使用它的 Tokio 运行时里创建该通道。基于同一通道克隆出来的
/// Producer 和 Consumer 会共用一条多路复用的 HTTP/2 连接。如果要在另一个
/// Tokio 运行时里使用 EventMesh，请在该运行时内重新建连，不要把本实例跨运行时生命周期传递。
///
/// HTTP/2 的流控作用于整条连接：如果流式消费者的处理很慢，可能会连带阻塞
/// 不相关的发布和心跳请求响应。当 Producer 与繁忙的流式 Consumer 需要彼此独立推进时，
/// 请分别调用 [`GrpcChannel::connect`] 建立各自独立的连接。
///
/// 同一通道及其所有克隆共用同一个客户端身份。在该通道上，无论投递模式是什么，
/// 同一消费者组和 Topic 只能由一条流独占。不同连接之间不共享这项本地检查；
/// 如果多个节点要消费相同的消费者组和 Topic，请使用互不相同的客户端身份（IP 和 PID）。
#[derive(Clone)]
pub struct GrpcChannel {
    pub(super) config: Arc<GrpcConfig>,
    channel: Channel,
    pub(super) streams: StreamRegistry,
}

impl GrpcChannel {
    fn new(config: GrpcConfig, channel: Channel) -> Self {
        Self {
            config: Arc::new(config),
            channel,
            streams: StreamRegistry::default(),
        }
    }

    /// 校验 `config` 并在当前 Tokio 运行时上建立一条独立连接。
    /// 10 秒的连接超时同时涵盖域名解析耗时。
    pub async fn connect(config: GrpcConfig) -> Result<Self> {
        config.validate()?;
        let channel = Self::finish_connect(Self::endpoint(&config)?.connect()).await?;
        Ok(Self::new(config, channel))
    }

    async fn finish_connect(
        connect: impl std::future::Future<
            Output = std::result::Result<Channel, tonic::transport::Error>,
        >,
    ) -> Result<Channel> {
        // 仅靠底层 connector 的 socket 超时无法限制 DNS 解析时间，这里在外层兜底。
        tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| Error::Timeout(CONNECT_TIMEOUT))?
            .map_err(Error::from)
    }

    fn endpoint(config: &GrpcConfig) -> Result<Endpoint> {
        validate_deadline(config.request_timeout()).map_err(Error::Config)?;
        let uri = format!("http://{}", config.endpoint().authority());
        let endpoint = Endpoint::from_shared(uri.clone())
            .map_err(|e| Error::Config(format!("bad endpoint {uri:?}: {e}")))?
            .connect_timeout(CONNECT_TIMEOUT)
            // 不能设置通道级全局请求超时，否则会误杀长生命周期的 `subscribe_stream` RPC。
            // publish、batch 和 request_reply 均改用单次请求的 gRPC deadline（见 `finish_unary`）。
            .keep_alive_while_idle(true)
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(100)));
        Ok(endpoint)
    }

    fn publisher_client(&self) -> PublisherServiceClient<Channel> {
        PublisherServiceClient::new(self.channel.clone())
            .max_decoding_message_size(self.config.max_decoding_message_size())
    }

    fn consumer_client(&self) -> ConsumerServiceClient<Channel> {
        ConsumerServiceClient::new(self.channel.clone())
            .max_decoding_message_size(self.config.max_decoding_message_size())
    }

    /// 发布单条事件，同时施加 gRPC deadline 和本地超时限制。
    pub(super) async fn publish(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        let timeout = self.config.request_timeout();
        let request = unary_request(event, timeout)?;
        Self::finish_unary(self.publisher_client().publish(request), timeout).await
    }

    /// 批量发布事件，使用与 [`GrpcChannel::publish`] 相同的单次请求 gRPC deadline。
    pub(super) async fn batch_publish(&self, events: PbCloudEventBatch) -> Result<PbCloudEvent> {
        let timeout = self.config.request_timeout();
        let request = unary_request(events, timeout)?;
        Self::finish_unary(self.publisher_client().batch_publish(request), timeout).await
    }

    /// 发送请求并等待回复。`timeout` 会作为 gRPC deadline 传给服务端，
    /// 超时时统一返回 [`Error::Timeout`]。
    pub(super) async fn request_reply(
        &self,
        event: PbCloudEvent,
        timeout: Duration,
    ) -> Result<PbCloudEvent> {
        let request = unary_request(event, timeout)?;
        Self::finish_unary(self.publisher_client().request_reply(request), timeout).await
    }

    /// 等待一元 RPC 完成，并将各类 deadline 超时统一转换为 [`Error::Timeout`]。
    ///
    /// 服务端可能返回 `DEADLINE_EXCEEDED`，而 tonic 的本地超时层会把超时错误
    /// 包装成 `CANCELLED`（附带特定错误源），不能依赖对端任意返回的错误文案判断。
    async fn finish_unary<T, F>(call: F, timeout: Duration) -> Result<T>
    where
        F: std::future::Future<Output = std::result::Result<tonic::Response<T>, tonic::Status>>,
    {
        // tonic 的通道超时只覆盖到收到 HTTP/2 响应头为止；
        // 这里再用本地超时把连接就绪、响应体以及 trailers 的等待一并兜住。
        match tokio::time::timeout(timeout, call)
            .await
            .map_err(|_| Error::Timeout(timeout))?
        {
            Ok(response) => Ok(response.into_inner()),
            Err(status) if Self::is_deadline_expiration(&status) => Err(Error::Timeout(timeout)),
            Err(status) => Err(Error::from(status)),
        }
    }

    fn is_deadline_expiration(status: &tonic::Status) -> bool {
        match status.code() {
            tonic::Code::DeadlineExceeded => true,
            tonic::Code::Cancelled => {
                let source = std::error::Error::source(status);
                std::iter::successors(source, |error| error.source())
                    .any(|error| error.is::<tonic::TimeoutExpired>())
            }
            _ => false,
        }
    }

    /// 通过 Webhook 方式订阅（服务端会向指定 URL POST 推送事件），
    /// 返回服务端确认的 CloudEvent。
    pub(super) async fn subscribe_webhook(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        Ok(self.consumer_client().subscribe(event).await?.into_inner())
    }

    /// 建立双向流订阅。请求流上发出的第一条消息应当是订阅用的 CloudEvent。
    ///
    /// 最多等待 15 秒以接收服务端的响应头；这个建流超时不会限制建好之后的流存活时长。
    /// 在 await 此 future 期间，单线程（current-thread）和多线程（multi-thread）
    /// Tokio 运行时都能正常驱动底层连接。
    pub(super) async fn subscribe_stream(
        &self,
        first: PbCloudEvent,
    ) -> Result<(
        tokio::sync::mpsc::Sender<PbCloudEvent>,
        Streaming<PbCloudEvent>,
    )> {
        let (tx, rx) = tokio::sync::mpsc::channel::<PbCloudEvent>(32);
        tx.send(first)
            .await
            .map_err(|e| Error::ChannelClosed(format!("stream open send: {e}")))?;
        let mut stream_client = self.consumer_client();

        // 只限制等待响应头的建流耗时，不为长连接订阅流设置整体 deadline。
        const STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
        let response = tokio::time::timeout(
            STREAM_OPEN_TIMEOUT,
            stream_client.subscribe_stream(Request::new(ReceiverStream::new(rx))),
        )
        .await
        .map_err(|_| Error::Timeout(STREAM_OPEN_TIMEOUT))??;
        Ok((tx, response.into_inner()))
    }

    pub(super) async fn unsubscribe(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        Ok(self
            .consumer_client()
            .unsubscribe(event)
            .await?
            .into_inner())
    }

    pub(super) async fn heartbeat(&self, event: PbCloudEvent) -> Result<PbCloudEvent> {
        Ok(HeartbeatServiceClient::new(self.channel.clone())
            .max_decoding_message_size(self.config.max_decoding_message_size())
            .heartbeat(Request::new(event))
            .await?
            .into_inner())
    }
}

#[cfg(test)]
mod tests;
