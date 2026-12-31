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
    config::{Endpoint, GrpcConfig, GrpcConsumerOptions},
    message::Message,
    subscription::Subscription,
    GrpcChannel, GrpcStreamConsumer, NotificationHandler,
};

struct PrintHandler;

impl NotificationHandler for PrintHandler {
    async fn notify(&self, message: Message) -> eventmesh::Result<()> {
        println!("received {:?}", message.kind());
        Ok(())
    }
}

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    let channel =
        GrpcChannel::connect(GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205)?)).await?;
    let consumer = GrpcStreamConsumer::open(
        channel,
        GrpcConsumerOptions::new("rust-sdk-grpc-stream"),
        [Subscription::new("rust-sdk-grpc-events")],
        PrintHandler,
    )
    .await?;
    consumer.join().await
}
