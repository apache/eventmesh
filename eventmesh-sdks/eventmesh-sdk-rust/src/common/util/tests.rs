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

use super::*;

#[cfg(any(feature = "grpc", feature = "http-client"))]
#[test]
fn business_id_is_thirty_digits() {
    let s = generate_business_id();
    assert_eq!(s.len(), 30);
    assert!(s.chars().all(|c| c.is_ascii_digit()));
}

#[test]
fn local_ip_returns_something() {
    let ip = local_ip_v4();
    assert!(!ip.is_empty());
}
