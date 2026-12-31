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

use super::{DeliveryMode, DeliveryType, Subscription};

#[test]
fn blank_topics_are_rejected() {
    assert!(Subscription::new("").validate().is_err());
    assert!(Subscription::new(" \t").validate().is_err());
    assert!(Subscription::new("topic").validate().is_ok());
}

#[test]
fn subscription_uses_eventmesh_wire_names() {
    let subscription = Subscription::new("t")
        .with_delivery_mode(DeliveryMode::Cluster)
        .with_delivery_type(DeliveryType::Async);
    let json = serde_json::to_string(&subscription).unwrap();
    assert_eq!(json, r#"{"topic":"t","mode":"CLUSTERING","type":"ASYNC"}"#);
    let decoded: Subscription = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, subscription);
}
