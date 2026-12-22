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

use eventmesh::{
    config::{Endpoint, TcpConfig},
    DeliveryType, EventMeshMessage, Message, Subscription, TcpClient,
};
use std::time::Duration;

const TOPIC: &str = "rust-sdk-tcp-requests";

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    // 与自带 Runtime 配置里的 eventMesh.server.maxEventSize 保持一致。
    let config = TcpConfig::new(Endpoint::new("127.0.0.1", 10_000)?).with_max_event_size(1000);
    let client = TcpClient::new(config)?;
    let consumer = client
        .request_consumer("rust-sdk-tcp-responders", |request: Message| async move {
            let request = request.into_event_mesh()?;
            Ok(EventMeshMessage::new(request.topic(), "pong")?.into())
        })
        .await?;
    consumer
        .subscribe(Subscription::new(TOPIC).with_delivery_type(DeliveryType::Sync))
        .await?;
    let producer = client.producer("rust-sdk-tcp-requesters").await?;

    // 默认配置的 EventMesh Runtime 会定期刷新 TCP 订阅路由，因此先等待首轮刷新完成后再发请求。
    tokio::time::sleep(Duration::from_secs(45)).await;

    // 给 Broker 侧请求留 15 秒 TTL，本地等待超时适当放宽到 20 秒以覆盖网络延迟。
    let request = EventMeshMessage::new(TOPIC, "ping")?.with_ttl_millis(15_000);
    let reply = producer
        .request_reply_with_timeout(request, Duration::from_secs(20))
        .await?;
    println!("reply: {}", reply.into_event_mesh()?.content());

    producer.shutdown();
    producer.join().await?;
    consumer.shutdown();
    consumer.join().await
}
