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

#[test]
fn success_only_when_explicit_zero() {
    assert!(PublishResponse::new("grpc", Some(0), None, None).is_success());
    assert!(!PublishResponse::new("grpc", Some(1), None, None).is_success());
}

#[test]
fn missing_code_is_not_success() {
    assert!(!PublishResponse::new("grpc", None, None, None).is_success());
    assert!(!PublishResponse::default().is_success());
}
