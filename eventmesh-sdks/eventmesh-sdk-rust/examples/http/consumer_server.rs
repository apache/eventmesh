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
    config::{ConsumerOptions, Credentials, Endpoint, EndpointSet, HttpConfig},
    subscription::Subscription,
    webhook::{notification_handler, WebhookOptions},
    HttpClient,
};

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    // Docker resolves this callback through host.docker.internal; use a reachable host
    // address when running EventMesh elsewhere.
    let endpoints = EndpointSet::new([Endpoint::new("127.0.0.1", 10_105)?])?;
    let client = HttpClient::new(
        HttpConfig::new(endpoints)
            // Credentials for the bundled Docker Compose runtime. Replace for your deployment.
            .with_credentials(Credentials::new().with_basic("eventmesh", "eventmesh")),
    )?;
    let consumer = client
        .consumer(
            ConsumerOptions::new("test-consumerGroup"),
            WebhookOptions::new("0.0.0.0:8080".parse().unwrap())
                // Allow up to 4 MiB for the whole percent-encoded form.
                .with_max_body_bytes(4 * 1024 * 1024)
                .with_advertise_url("http://host.docker.internal:8080/eventmesh/callback"),
            [Subscription::new("test-topic-rust-sdk")],
            notification_handler(|message| async move {
                println!("received {:?}", message.kind());
                Ok(())
            }),
        )
        .await?;
    let result = tokio::select! {
        result = consumer.join() => result,
        signal = tokio::signal::ctrl_c() => signal.map_err(eventmesh::Error::from),
    };
    // Unregister even if the callback server stopped before Ctrl-C.
    match (result, consumer.close().await) {
        (Err(operation), Err(shutdown)) => Err(eventmesh::Error::Cleanup {
            operation: Box::new(operation),
            shutdown: Box::new(shutdown),
        }),
        (operation, shutdown) => operation.and(shutdown),
    }
}
