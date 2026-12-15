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
    config::{Endpoint, GrpcConfig, ProducerOptions},
    EventMeshMessage, GrpcChannel, GrpcProducer, Message,
};

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    let channel =
        GrpcChannel::connect(GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?)).await?;
    let producer = GrpcProducer::new(channel, ProducerOptions::new("test-producerGroup"))?;
    let messages = (1..=3)
        .map(|index| {
            EventMeshMessage::new(
                "test-topic-rust-sdk",
                format!("hello from rust batch #{index}"),
            )
            .map(Message::from)
        })
        .collect::<eventmesh::Result<Vec<_>>>()?;

    // A successful batch response does not confirm individual broker writes.
    let receipt = producer.publish_batch(messages).await?;
    println!("Runtime accepted the batch with code {}", receipt.code);
    Ok(())
}
