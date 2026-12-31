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

use cloudevents::{EventBuilder, EventBuilderV10};
use eventmesh::{
    config::{Endpoint, TcpConfig},
    Error, TcpClient,
};

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    // EventMesh 当前的 Java TCP 编解码器会根据 `datacontenttype` 来选择整个
    // CloudEvent 的序列化器。因此通过 TCP 发送 CloudEvents 时，即使负载本身是普通
    // JSON，也必须将它设为 `application/cloudevents+json`。HTTP 和 gRPC 没有这个兼容性限制。
    let event = EventBuilderV10::new()
        .id("rust-example-1")
        .source("urn:eventmesh:rust-example")
        .ty("com.example.created")
        .subject("rust-sdk-tcp-events")
        .data(
            "application/cloudevents+json",
            serde_json::json!({"message": "hello"}),
        )
        .build()
        .map_err(|error| Error::InvalidArgument(format!("invalid CloudEvent: {error}")))?;

    let client = TcpClient::new(TcpConfig::new(Endpoint::new("127.0.0.1", 10_000)?))?;
    let producer = client.producer("rust-sdk-tcp-producer").await?;
    println!("published: {:?}", producer.publish(event).await?);
    producer.shutdown();
    producer.join().await
}
