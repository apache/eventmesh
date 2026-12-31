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
fn cleanup_result_preserves_one_or_both_failures() {
    assert_eq!(combine_cleanup_results(Ok("done"), Ok(())).unwrap(), "done");

    let operation_only: Result<()> =
        combine_cleanup_results(Err(Error::InvalidArgument("unregister".into())), Ok(()));
    assert!(matches!(
        operation_only,
        Err(Error::InvalidArgument(message)) if message == "unregister"
    ));

    let shutdown_only = combine_cleanup_results(Ok(()), Err(Error::ChannelClosed("join".into())));
    assert!(matches!(
        shutdown_only,
        Err(Error::ChannelClosed(message)) if message == "join"
    ));

    let both: Result<()> = combine_cleanup_results(
        Err(Error::InvalidArgument("unregister".into())),
        Err(Error::ChannelClosed("join".into())),
    );
    match both {
        Err(Error::Cleanup {
            operation,
            shutdown,
        }) => {
            assert!(matches!(
                *operation,
                Error::InvalidArgument(ref message) if message == "unregister"
            ));
            assert!(matches!(
                *shutdown,
                Error::ChannelClosed(ref message) if message == "join"
            ));
        }
        other => panic!("expected combined cleanup error, got {other:?}"),
    }
}
