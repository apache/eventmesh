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
    config::{ConsumerOptions, Endpoint, GrpcConfig},
    GrpcChannel, GrpcWebhookConsumer, Subscription,
};

const TOPIC: &str = "test-topic-rust-sdk";
const DEFAULT_WEBHOOK_URL: &str = "http://host.docker.internal:8080/eventmesh/callback";

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    // Start an HTTP endpoint first. The bundled Docker Runtime reaches the
    // host via host.docker.internal. Override the URL for other deployments.
    let webhook_url =
        std::env::var("EVENTMESH_WEBHOOK_URL").unwrap_or_else(|_| DEFAULT_WEBHOOK_URL.to_owned());
    let channel =
        GrpcChannel::connect(GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?)).await?;
    let consumer =
        GrpcWebhookConsumer::new(channel, ConsumerOptions::new("test-consumerGroup")).await?;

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
    // An unconfirmed registration requires an explicit decision before removal.
    let shutdown = consumer.close().await;
    if consumer.delivery_needs_verification() {
        eprintln!("Verify delivery for every topic still expected in this consumer group.");
    }
    match (result, shutdown) {
        (Err(operation), Err(shutdown)) => Err(eventmesh::Error::Cleanup {
            operation: Box::new(operation),
            shutdown: Box::new(shutdown),
        }),
        (operation, shutdown) => operation.and(shutdown),
    }
}
