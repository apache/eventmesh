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
    config::{Credentials, Endpoint, HttpConfig},
    message::{EventMeshMessage, Message},
    HttpClient,
};

#[tokio::main]
async fn main() -> eventmesh::Result<()> {
    let endpoint = Endpoint::new("127.0.0.1", 10_105)?;
    let client = HttpClient::new(
        HttpConfig::new(endpoint)
            // Credentials for the bundled Docker Compose runtime. Replace for your deployment.
            .with_credentials(Credentials::new().with_basic("eventmesh", "eventmesh")),
    )?;
    let producer = client.producer("test-producerGroup")?;
    let receipt = producer
        .publish(Message::from(EventMeshMessage::new(
            "test-topic-rust-sdk",
            "hello from rust",
        )?))
        .await?;
    println!("published: {receipt:?}");
    Ok(())
}
