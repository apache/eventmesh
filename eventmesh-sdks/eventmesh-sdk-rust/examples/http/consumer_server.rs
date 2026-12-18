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
    config::{Credentials, Endpoint, HttpConfig},
    subscription::Subscription,
    webhook::WebhookOptions,
    HttpClient, Message,
};

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    // Docker 环境默认通过 host.docker.internal 访问宿主机回调；如果 EventMesh
    // 部署在其他环境，请换成 Runtime 实际可达的主机地址。
    let endpoint = Endpoint::new("127.0.0.1", 10_105)?;
    let client = HttpClient::new(
        HttpConfig::new(endpoint)
            // 这里使用的是自带 Docker Compose Runtime 的默认凭据，正式部署请替换。
            .with_credentials(Credentials::new().with_basic("eventmesh", "eventmesh")),
    )?;
    let consumer = client
        .consumer(
            "rust-sdk-http-managed",
            WebhookOptions::new("0.0.0.0:8080".parse().unwrap())
                // 整个 URL 百分号编码表单请求体的最大允许体积设为 4 MiB。
                .with_max_body_bytes(4 * 1024 * 1024)
                .with_advertise_url("http://host.docker.internal:8080/eventmesh/callback"),
            [Subscription::new("rust-sdk-http-events")],
            |message: Message| async move {
                println!("received {:?}", message.kind());
                Ok(())
            },
        )
        .await?;
    let result = tokio::select! {
        result = consumer.join() => result,
        signal = tokio::signal::ctrl_c() => signal.map_err(eventmesh::Error::from),
    };
    // 即使回调服务在按下 Ctrl-C 前就提前退出了，也要执行反注册清理。
    combine_cleanup_results(result, consumer.close().await)
}
