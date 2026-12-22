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

#[cfg(feature = "grpc")]
#[test]
fn only_grpc_supplies_java_compatible_default_credentials() {
    let endpoint = Endpoint::new("127.0.0.1", 10_205).unwrap();
    let grpc = GrpcConfig::new(endpoint.clone());
    assert_eq!(grpc.credentials().username(), "username");
    assert_eq!(grpc.credentials().password(), "passwd");
    assert!(Credentials::default().username().is_empty());
    assert!(Credentials::default().password().is_empty());
    assert!(TcpConfig::new(endpoint.clone())
        .credentials()
        .username()
        .is_empty());
    assert!(HttpConfig::new(endpoint)
        .credentials()
        .username()
        .is_empty());
    let explicit = grpc.with_credentials(Credentials::new().with_basic("alice", "secret"));
    assert_eq!(explicit.credentials().username(), "alice");
    assert_eq!(explicit.credentials().password(), "secret");
}

#[test]
fn endpoint_brackets_ipv6_authorities() {
    let endpoint = Endpoint::new("::1", 10_205).unwrap();
    assert_eq!(endpoint.authority(), "[::1]:10205");
}

#[test]
fn endpoint_rejects_a_url_or_embedded_port() {
    assert!(Endpoint::new("http://localhost", 10_105).is_err());
    assert!(Endpoint::new("localhost:10105", 10_105).is_err());
    for host in [
        "host1@host2",
        r"host1\orders",
        "%65xample.org",
        "[host]",
        "a\0b",
        "mesh..org",
    ] {
        assert!(Endpoint::new(host, 10_105).is_err(), "{host:?}");
    }
    for host in ["mesh-1.example.org", "mesh_1", "127.0.0.1", "[::1]"] {
        assert!(Endpoint::new(host, 10_105).is_ok(), "{host}");
    }
}

#[cfg(feature = "grpc")]
#[test]
fn grpc_rejects_tokens_before_connecting() {
    let config = GrpcConfig::new(Endpoint::new("localhost", 10_205).unwrap());
    let credentials = Credentials::new().with_basic("alice", "secret");
    let error = config
        .clone()
        .with_credentials(credentials.clone().with_token("sensitive"))
        .validate()
        .unwrap_err();
    assert!(matches!(error, Error::Config(_)));
    assert!(!error.to_string().contains("sensitive"));
    config
        .with_credentials(credentials.with_token(""))
        .validate()
        .unwrap();
}

#[cfg(feature = "grpc")]
#[test]
fn grpc_stream_options_own_handler_concurrency() {
    let options = GrpcConsumerOptions::new("orders").with_max_concurrent_handlers(8);
    assert_eq!(options.group(), "orders");
    assert_eq!(options.max_concurrent_handlers(), 8);
}

#[cfg(feature = "http-client")]
#[test]
fn http_proxy_from_env_is_explicit() {
    let config = HttpConfig::new(Endpoint::new("127.0.0.1", 10_105).unwrap());
    assert!(!config.proxy_from_env());
    assert!(config.with_proxy_from_env(true).proxy_from_env());
}

#[test]
fn http_accepts_one_endpoint_or_a_nonempty_set() {
    let endpoint = Endpoint::new("localhost", 10_105).unwrap();
    let single = HttpConfig::new(endpoint.clone());
    let set = HttpConfig::new(EndpointSet::new([endpoint]).unwrap());
    assert_eq!(single.endpoints(), set.endpoints());
}

#[test]
fn endpoint_authority_brackets_ipv6_host() {
    assert_eq!(
        Endpoint::new("::1", 10_000).unwrap().authority(),
        "[::1]:10000"
    );
}

#[test]
fn endpoint_set_requires_an_endpoint() {
    assert!(EndpointSet::new(Vec::new()).is_err());
}

#[test]
fn transports_keep_their_protocol_specific_default_timeouts() {
    let endpoint = Endpoint::new("127.0.0.1", 10_205).unwrap();
    assert_eq!(
        GrpcConfig::new(endpoint.clone()).request_timeout(),
        DEFAULT_GRPC_REQUEST_TIMEOUT
    );
    assert_eq!(
        HttpConfig::new(endpoint.clone()).request_timeout(),
        DEFAULT_HTTP_REQUEST_TIMEOUT
    );
    assert_eq!(
        TcpConfig::new(endpoint.clone()).request_timeout(),
        DEFAULT_TCP_REQUEST_TIMEOUT
    );
    let tcp = TcpConfig::new(endpoint);
    assert_eq!(tcp.connect_timeout(), DEFAULT_TCP_CONNECT_TIMEOUT);
    assert_eq!(tcp.control_timeout(), DEFAULT_TCP_CONTROL_TIMEOUT);
}

#[test]
fn endpoint_weights_accept_all_positive_u32_values() {
    let endpoint = Endpoint::new("first", 10_105).unwrap();
    assert!(endpoint.clone().with_weight(0).is_err());
    let first = endpoint.with_weight(u32::MAX).unwrap();
    let second = Endpoint::new("second", 10_105)
        .unwrap()
        .with_weight(u32::MAX)
        .unwrap();
    let endpoints = EndpointSet::new([first, second]).unwrap();
    assert!(endpoints
        .endpoints()
        .iter()
        .all(|node| node.weight() == u32::MAX));
}

#[test]
fn request_timeouts_are_set_on_each_transport() {
    let endpoint = Endpoint::new("localhost", 10_105).unwrap();
    let timeout = Duration::from_secs(7);
    assert_eq!(
        GrpcConfig::new(endpoint.clone())
            .with_request_timeout(timeout)
            .request_timeout(),
        timeout
    );
    assert_eq!(
        HttpConfig::new(endpoint.clone())
            .with_request_timeout(timeout)
            .request_timeout(),
        timeout
    );
    assert_eq!(
        TcpConfig::new(endpoint)
            .with_request_timeout(timeout)
            .request_timeout(),
        timeout
    );
}

#[cfg(feature = "grpc")]
#[test]
fn grpc_heartbeat_matches_java_by_default_and_cannot_be_zero() {
    let config = GrpcConfig::new(Endpoint::new("localhost", 10_205).unwrap());
    assert_eq!(config.heartbeat_interval(), Duration::from_secs(30));
    assert!(config
        .with_heartbeat_interval(Duration::ZERO)
        .validate()
        .is_err());
}

#[cfg(feature = "grpc")]
#[test]
fn grpc_config_rejects_zero_request_timeout() {
    let config = GrpcConfig::new(Endpoint::new("127.0.0.1", 10_205).unwrap())
        .with_request_timeout(Duration::ZERO);
    assert!(config.validate().is_err());
}

#[cfg(feature = "tcp")]
#[test]
fn tcp_event_size_limit_is_opt_in_and_positive() {
    let config = TcpConfig::new(Endpoint::new("localhost", 10_000).unwrap());
    assert_eq!(config.max_event_size(), None);
    assert!(config.clone().with_max_event_size(0).validate().is_err());
    assert_eq!(
        config.with_max_event_size(1000).max_event_size(),
        Some(1000)
    );
}

#[cfg(feature = "tcp")]
#[test]
fn disabled_reconnect_ignores_unused_backoff_settings() {
    let policy = ReconnectPolicy::default().with_max_backoff(Duration::ZERO);
    assert!(policy.validate().is_err());
    policy.with_max_retries(0).validate().unwrap();
}

#[cfg(feature = "tcp")]
#[test]
fn tcp_config_rejects_invalid_timing_values() {
    let endpoint = Endpoint::new("127.0.0.1", 10_000).unwrap();
    assert!(TcpConfig::new(endpoint.clone())
        .with_heartbeat_interval(Duration::ZERO)
        .validate()
        .is_err());
    assert!(TcpConfig::new(endpoint.clone())
        .with_connect_timeout(Duration::ZERO)
        .validate()
        .is_err());
    assert!(TcpConfig::new(endpoint.clone())
        .with_control_timeout(Duration::ZERO)
        .validate()
        .is_err());
    assert!(TcpConfig::new(endpoint)
        .with_reconnect(
            ReconnectPolicy::default()
                .with_initial_backoff(Duration::from_secs(2))
                .with_max_backoff(Duration::from_secs(1)),
        )
        .validate()
        .is_err());
}

#[cfg(all(feature = "http-client", feature = "grpc"))]
#[test]
fn http_and_grpc_require_decimal_process_ids_without_narrowing_to_i32() {
    let endpoint = Endpoint::new("127.0.0.1", 10_205).unwrap();
    let configs = |pid: &str| {
        let identity = Identity::default().with_process_id(pid);
        let grpc = GrpcConfig::new(endpoint.clone()).with_identity(identity.clone());
        let http = HttpConfig::new(endpoint.clone()).with_identity(identity);
        (grpc, http)
    };
    for pid in ["", " ", "worker-42", "-1", "+42", "42 "] {
        let (grpc, http) = configs(pid);
        assert!(matches!(
            crate::GrpcChannel::connect_lazy(grpc),
            Err(Error::Config(_))
        ));
        assert!(matches!(
            crate::HttpClient::new(http),
            Err(Error::Config(_))
        ));
    }
    for pid in ["0042", "2147483648"] {
        let (grpc, http) = configs(pid);
        grpc.validate().unwrap();
        http.validate().unwrap();
        assert_eq!(grpc.identity().process_id(), pid);
        assert_eq!(http.identity().process_id(), pid);
    }
}

#[cfg(any(feature = "grpc", feature = "http-client", feature = "tcp"))]
#[test]
fn role_groups_must_not_be_blank() {
    assert!(validate_group("producer", "  ").is_err());
    assert!(validate_group("consumer", "").is_err());
}

#[cfg(feature = "grpc")]
#[test]
fn grpc_reply_producer_has_an_independent_nonblank_group() {
    let options = GrpcConsumerOptions::new("orders");
    assert_eq!(options.reply_producer_group(), "DefaultProducerGroup");
    let options = options.with_reply_producer_group(" ");
    assert!(options.validate(true).is_err());
    options.validate(false).unwrap();
    assert!(GrpcConsumerOptions::new(" ").validate(false).is_err());
}

#[cfg(feature = "grpc")]
#[test]
fn grpc_handler_concurrency_must_not_be_zero() {
    assert!(GrpcConsumerOptions::new("orders")
        .with_max_concurrent_handlers(0)
        .validate(false)
        .is_err());
}
