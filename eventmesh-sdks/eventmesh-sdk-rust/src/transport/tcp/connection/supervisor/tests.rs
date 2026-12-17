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
fn only_a_terminal_write_timeout_reaches_join() {
    let timeout = std::time::Duration::from_secs(2);
    let exit = |attempt, retries| {
        on_socket_exit(
            IoExitReason::IoError(Error::Timeout(timeout)),
            None,
            None,
            attempt,
            retries,
            false,
        )
    };
    assert!(matches!(exit(0, 1), ExitDecision::Reconnect(None)));
    for retries in [0, 1] {
        assert!(matches!(
            exit(retries, retries),
            ExitDecision::Stop(Err(Error::Timeout(duration))) if duration == timeout
        ));
    }
}

#[test]
fn shutdown_distinguishes_terminal_delivery_failures_from_interrupted_recovery() {
    let failed = || {
        Some(DeliveryFailure::Processing(Error::handler(
            "handler failed",
        )))
    };
    let exit = |delivery, retries| {
        on_socket_exit(IoExitReason::Cancelled, delivery, None, 0, retries, true)
    };
    assert!(matches!(exit(None, 0), ExitDecision::Stop(Ok(()))));
    assert!(matches!(exit(failed(), 1), ExitDecision::Stop(Ok(()))));
    assert!(matches!(
        exit(failed(), 0),
        ExitDecision::Stop(Err(Error::Handler(_)))
    ));
}

#[test]
fn shutdown_only_interrupts_recovery_while_the_last_socket_is_alive() {
    let stop = |reason| on_socket_exit(reason, None, Some(Error::handler("original")), 1, 1, true);
    assert!(matches!(
        stop(IoExitReason::Cancelled),
        ExitDecision::Stop(Ok(()))
    ));
    for reason in [
        IoExitReason::ServerClosed,
        IoExitReason::IoError(Error::Io(std::io::Error::other("connection lost"))),
        IoExitReason::SlowConsumer,
    ] {
        assert!(matches!(
            stop(reason),
            ExitDecision::Stop(Err(Error::Handler(_)))
        ));
    }
}

#[test]
fn recovery_keeps_the_first_failure_until_the_last_socket_is_lost() {
    let decode = DeliveryFailure::Decode(Error::InvalidMessage("malformed push".into()));
    let ExitDecision::Reconnect(failure) =
        on_socket_exit(IoExitReason::Cancelled, Some(decode), None, 0, 1, false)
    else {
        panic!("the first failure must allow one retry");
    };
    let heartbeat =
        IoExitReason::HeartbeatFailed(Error::Timeout(std::time::Duration::from_secs(1)));
    assert!(matches!(
        on_socket_exit(heartbeat, None, failure, 1, 1, false),
        ExitDecision::Stop(Err(Error::InvalidMessage(_)))
    ));
}
