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
fn webhook_urls_must_be_absolute_http_urls() {
    assert!(validate_webhook_url("http://127.0.0.1:8080/callback").is_ok());
    assert!(validate_webhook_url("https://example.com/callback").is_ok());
    assert!(validate_webhook_url("/callback").is_err());
    assert!(validate_webhook_url("ftp://example.com/callback").is_err());
    assert!(validate_webhook_url("http://0.0.0.0:8080/callback").is_err());
    assert!(validate_webhook_url("http://[::]:8080/callback").is_err());
    assert!(validate_webhook_url(" ").is_err());
}

#[test]
fn webhook_urls_require_a_host_and_a_valid_explicit_port() {
    for url in [
        "http://localhost/callback",
        "https://example.com:65535/callback",
        "http://127.0.0.1:1/callback",
        "https://[2001:db8::1]/callback",
        "http://[::1]:8080/callback",
    ] {
        assert!(validate_webhook_url(url).is_ok(), "{url}");
    }
    for url in [
        "http://:80/callback",
        "http://example.org:/callback",
        "http://example.org:bogus/callback",
        "http://example.org:+80/callback",
        "http://127.0.0.1:65536/callback",
        "http://example.org:0/callback",
        "http://[::1]:65536/callback",
        "http://[bad]:8080/callback",
        "http://[0:0:0:0:0:0:0:0]/callback",
    ] {
        assert!(
            matches!(
                validate_webhook_url(url),
                Err(crate::Error::InvalidArgument(_))
            ),
            "{url}"
        );
    }
}

#[cfg(feature = "http-server")]
#[test]
fn local_path_is_literal_and_overrides_the_advertised_route() {
    let addr = "127.0.0.1:8080".parse().unwrap();
    for path in [
        "relative", "/{id}", "/:id", "/a/*path", "/a?b", "/a#b", "/a b",
    ] {
        assert!(
            WebhookOptions::new(addr)
                .with_local_path(path)
                .managed_route()
                .is_err(),
            "{path}"
        );
    }
    let options = WebhookOptions::new(addr).with_local_path("/orders");
    assert_eq!(options.url(addr), "http://127.0.0.1:8080/orders");
    assert_eq!(options.route().unwrap(), "/orders");
}

#[cfg(feature = "http-server")]
#[test]
fn unspecified_bind_address_requires_an_advertise_url() {
    let options = WebhookOptions::new("0.0.0.0:8080".parse().unwrap());
    assert!(options.managed_route().is_err());
    assert!(options
        .with_advertise_url("http://127.0.0.1:8080/eventmesh/callback")
        .managed_route()
        .is_ok());
}
