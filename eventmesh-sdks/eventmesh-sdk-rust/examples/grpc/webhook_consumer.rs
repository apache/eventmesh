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
    combine_cleanup_results,
    config::{Endpoint, GrpcConfig},
    GrpcChannel, GrpcWebhookConsumer, Subscription,
};

const TOPIC: &str = "rust-sdk-grpc-events";
const DEFAULT_WEBHOOK_URL: &str = "http://host.docker.internal:8080/eventmesh/callback";

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    // 请先启动本地 HTTP 回调服务。自带的 Docker Runtime 默认通过 host.docker.internal
    // 访问宿主机；如果是其他部署环境，请通过环境变量覆盖回调 URL。
    let webhook_url =
        std::env::var("EVENTMESH_WEBHOOK_URL").unwrap_or_else(|_| DEFAULT_WEBHOOK_URL.to_owned());
    let channel =
        GrpcChannel::connect(GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?)).await?;
    let consumer = GrpcWebhookConsumer::new(channel, "rust-sdk-grpc-webhook")?;

    let result: eventmesh::Result<()> = async {
        consumer
            .subscribe([Subscription::new(TOPIC)], webhook_url)
            .await?;
        println!("registered {TOPIC}, press Ctrl-C to unregister and exit");
        tokio::select! {
            result = consumer.join() => result,
            signal = tokio::signal::ctrl_c() => signal.map_err(eventmesh::Error::from),
        }
    }
    .await;
    // 如果注册状态尚未确认，在移除前需要先明确处理策略。
    let shutdown = consumer.close().await;
    // 变更结果不明确时，需要核对当前消费组下剩余所有 Topic 的投递是否正常。
    combine_cleanup_results(result, shutdown)
}
