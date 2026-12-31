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
    config::{Endpoint, TcpConfig},
    message::Message,
    subscription::Subscription,
    NotificationHandler, TcpClient,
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
    let client = TcpClient::new(TcpConfig::new(Endpoint::new("127.0.0.1", 10_000)?))?;
    let consumer = client
        .consumer("rust-sdk-tcp-consumer", PrintHandler)
        .await?;
    consumer
        .subscribe(Subscription::new("rust-sdk-tcp-events"))
        .await?;
    let result = tokio::select! {
        result = consumer.join() => return result,
        signal = tokio::signal::ctrl_c() => signal,
    };
    let drain = async {
        result?;
        consumer.unsubscribe_all().await?;
        consumer.drain().await
    }
    .await;
    consumer.shutdown();
    combine_cleanup_results(drain, consumer.join().await)
}
